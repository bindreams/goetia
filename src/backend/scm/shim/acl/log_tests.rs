//! The check of a daemon's own `logs:` path, on folders and files these tests make in a temporary directory
//! (ordinary files, with permissions the tests set on them: no system state is touched), and on stated entries for
//! the file the shim would make.

use std::fs;
use std::path::{Path, PathBuf};

use skuld::temp_dir;

use super::*;
use crate::backend::scm::default_log::{AppendOutcome, open_appending};
use crate::backend::scm::shim::acl::acl_tests::windows::junction;
use crate::backend::scm::shim::acl::acl_tests::{FULL, OBJECT_INHERIT, allow, users};
use crate::backend::scm::sid::{administrators, owner_rights, sid_display, sid_from_parts, system};
use crate::backend::scm::test_support::set_dacl;
use crate::elevation::test_support::process_user_sid;
use crate::testing::groups::root_dirs;
use crate::testing::{printed_statements, run_printed_commands};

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
    Descriptor::from_sddl(&sddl)
        .unwrap()
        .create_each(std::slice::from_ref(&folder), &Judged::Unjudged)
        .unwrap();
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

/// How the tests' install names the daemon's account, shown only where the account's SID has no name.
const GIVEN_NAME: &str = "the daemon as the spec names it";

fn check(log: &Path) -> Result<()> {
    check_log(&id(), log, &daemon(), GIVEN_NAME)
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

/// The refusal of `log`, for a folder that does not exist or for the path itself, as the report the CLI prints writes it.
fn missing_refusal(log: &Path) -> String {
    match check(log) {
        Err(e @ (Error::LogFolderMissing(_) | Error::Invalid { .. })) => e.report().to_string(),
        other => panic!("{} must be refused: {other:?}", log.display()),
    }
}

/// That `said` prints no statement to run.
fn assert_no_statement(said: &str) {
    assert!(printed_statements(said).is_empty(), "{said}");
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
        .create_each(&[outer.join("loose")], &Judged::Unjudged)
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

/// While the log is not there its folder may be empty, and an account that can change an empty folder's attributes
/// can make it a junction that leads the shim's open anywhere.
#[skuld::test]
fn an_account_that_can_change_the_logs_folders_attributes_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let folder = make_folder(&dir.canonicalize().unwrap(), "app", "(A;;0x100;;;BU)");

    let (path, right, account) = unsafe_refusal(&folder.join("app.log"));

    assert_eq!((path, right), (display_path(&folder), MAKE_A_JUNCTION_OF));
    assert_eq!(account, account_name(&users()));
}

/// Folders whose `OWNER RIGHTS` entry gives the owner modify, passed on to files, as an administrator may set it:
/// for files alone, and for the folder too.
fn owner_rights_folders(dir: &Path) -> [PathBuf; 2] {
    let root = dir.canonicalize().unwrap();
    [
        make_folder(&root, "files", "(A;OIIO;0x1301bf;;;OW)"),
        make_folder(&root, "both", "(A;OI;0x1301bf;;;OW)"),
    ]
}

#[skuld::test]
fn a_log_to_be_made_in_a_folder_with_an_owner_rights_entry_passes(#[fixture(temp_dir)] dir: &Path) {
    for folder in owner_rights_folders(dir) {
        let log = folder.join("app.log");

        assert!(check(&log).is_ok(), "{}: {:?}", log.display(), check(&log));
    }
}

/// Windows keeps an `OWNER RIGHTS` entry as it is in the file that inherits it, where it stands for the file's
/// owner: the daemon's account, which made it. Such a log passes the install after the one that saw it made.
#[skuld::test]
fn a_log_that_inherited_an_owner_rights_entry_passes(#[fixture(temp_dir)] dir: &Path) {
    for folder in owner_rights_folders(dir) {
        let log = folder.join("app.log");
        fs::write(&log, "x").unwrap();
        let held = read_path(&log).unwrap();
        assert!(
            held.dacl.iter().flatten().any(|ace| ace.trustee == owner_rights()),
            "the file holds the entry as it was: {held:?}"
        );

        assert!(check(&log).is_ok(), "{}: {:?}", log.display(), check(&log));
    }
}

/// That the daemon can open `log` as the shim does, for append, making it when it is not there: the shim's own open,
/// made by this process, the daemon of these tests. It shows the daemon's own grant only when this process is not
/// elevated: an elevated one passes on Administrators' access.
fn assert_the_daemon_can_append(log: &Path) {
    match open_appending(log, true) {
        Ok(AppendOutcome::Opened(_)) => {}
        Ok(AppendOutcome::Link) => panic!("{} is a link", log.display()),
        Err(e) => panic!("the daemon cannot append to {}: {e}", log.display()),
    }
}

/// A refusal of a path that is there names what it refused and prints no command: it points to a new folder, whose
/// commands install prints, whatever was refused. A log that is there is not said to be made again once deleted: the
/// daemon may not be able to make it.
#[skuld::test]
fn a_refusal_of_what_is_there_names_it_and_prints_no_command(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();

    // The log's folder: users may add entries to it.
    let explicit = make_folder(&root, "explicit", "(A;OICI;0x2;;;BU)");
    // The log the shim would make: the folder passes users the right to write it.
    let passes_on = make_folder(&root, "passes-on", "(A;OIIO;0x2;;;BU)");
    // A log that is there: an entry of its own lets users write it, or one it inherited.
    let own_entry = make_folder(&root, "own-entry", "");
    make_file_with(&own_entry.join("app.log"), "(A;;FA;;;BU)");
    let inherited = make_folder(&root, "inherited", "(A;OIIO;FA;;;BU)");
    fs::write(inherited.join("app.log"), "x").unwrap();
    // A folder on the way, which may be anyone's (a user's profile): users may delete it.
    let outer = root.join("outer");
    let sddl = format!(
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;{})(A;;0x10000;;;BU)",
        sid_display(&daemon())
    );
    Descriptor::from_sddl(&sddl)
        .unwrap()
        .create_each(std::slice::from_ref(&outer), &Judged::Unjudged)
        .unwrap();
    let below_outer = make_folder(&outer, "app", "");
    // A link on the way that users may retarget.
    let link = root.join("to-safe");
    junction(&link, &make_folder(&root, "safe", ""));
    let sddl = format!(
        "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{})(A;;0x100;;;BU)",
        sid_display(&daemon())
    );
    set_dacl(&Descriptor::from_sddl(&sddl).unwrap(), &link).unwrap();

    for (folder, refused) in [
        (&explicit, display_path(&explicit)),
        (&passes_on, display_path(&passes_on.join("app.log"))),
        (&own_entry, display_path(&own_entry.join("app.log"))),
        (&inherited, display_path(&inherited.join("app.log"))),
        (&below_outer, display_path(&outer)),
        (&link, display_path(&link)),
    ] {
        let log = folder.join("app.log");
        let (path, ..) = unsafe_refusal(&log);
        assert_eq!(path, refused, "the refusal names what it refused");

        let said = check(&log).unwrap_err().report().to_string();
        assert!(
            said.contains("in a folder of its own that does not exist yet"),
            "{said}"
        );
        assert_no_statement(&said);
        assert!(!said.contains("delete the log"), "{said}");
    }
}

/// The owner and entries of `folder`, as SIDs, for a failure to show.
fn described(folder: &Path) -> String {
    match read_path(folder) {
        Ok(security) => {
            let entries: Vec<String> = security
                .dacl
                .iter()
                .flatten()
                .map(|ace| {
                    format!(
                        "{} {} {:#x} flags {:#x}",
                        if ace.allow { "allow" } else { "deny" },
                        sid_display(&ace.trustee),
                        ace.mask,
                        ace.flags
                    )
                })
                .collect();
            format!(
                "{}: owner {}, protected {}, entries [{}]",
                folder.display(),
                sid_display(&security.owner),
                security.protected,
                entries.join("; ")
            )
        }
        Err(e) => format!("{}: {e}", folder.display()),
    }
}

/// Runs the statements the refusal of `log`, whose folders from `first_missing` down are missing, prints, and asserts
/// that they made each of those folders, owned by Administrators, and that the path then passes and the daemon can
/// append to the log.
fn assert_the_printed_commands_make_the_path_pass(log: &Path, first_missing: &Path) {
    let said = missing_refusal(log);
    run_printed_commands(&said);

    let made: Vec<&Path> = log
        .parent()
        .unwrap()
        .ancestors()
        .take_while(|folder| folder.starts_with(first_missing))
        .collect();
    let shown: Vec<String> = made.iter().map(|folder| described(folder)).collect();
    for folder in &made {
        let owner = read_path(folder).map(|security| security.owner);
        assert_eq!(owner.ok(), Some(administrators()), "{}: {shown:#?}", folder.display());
    }
    assert!(check(log).is_ok(), "{said}\n{:?}\nmade: {shown:#?}", check(log));
    assert_the_daemon_can_append(log);
}

/// The commands a missing folder's refusal prints, run as printed, make the path pass and leave the daemon able to
/// append to the log. The first missing folder is in one that passes on what lets users change what is made in it.
/// Setting an owner of Administrators needs an elevated token.
#[skuld::test]
fn the_commands_a_missing_folder_prints_make_the_path_pass(
    #[fixture(root_dirs)] _elevated: &(),
    #[fixture(temp_dir)] dir: &Path,
) {
    let open = make_folder(&dir.canonicalize().unwrap(), "open", "(A;OICIIO;FA;;;BU)");
    let first_missing = open.join("missing");

    assert_the_printed_commands_make_the_path_pass(&first_missing.join("app").join("app.log"), &first_missing);
}

/// What a shell would expand or end a quoted path at is in the names of the folders the commands make, as it is:
/// cmd's `%NAME%`, PowerShell's `$name`, its quotes (`'` and `’`), a wildcard's `[`, and two spaces.
#[skuld::test]
fn the_commands_make_folders_named_with_what_a_shell_expands_as_they_are_named(
    #[fixture(root_dirs)] _elevated: &(),
    #[fixture(temp_dir)] dir: &Path,
) {
    let open = make_folder(&dir.canonicalize().unwrap(), "open", "");
    let first_missing = open.join("%TEMP%");
    let log = first_missing.join("$x [1] it's  q’z").join("app.log");

    assert_the_printed_commands_make_the_path_pass(&log, &first_missing);
}

/// The statements build one security descriptor, its owner Administrators and its entries by SID (one with no name
/// yet among them), then make each folder with it, outermost first; no statement acts on a path that is there. A
/// daemon that runs as SYSTEM or Administrators already holds full control: no entry of its own.
#[skuld::test]
fn the_statements_for_missing_folders_grant_by_sid_and_make_each_folder_outermost_first() {
    let folders = [r"C:\logs", r"C:\logs\app"];
    let rule = |sid: &str, rights: &str| {
        format!(
            "$goetiaLogAcl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule(\
             [System.Security.Principal.SecurityIdentifier]'{sid}', '{rights}', 'ContainerInherit, ObjectInherit', \
             'None', 'Allow')))"
        )
    };
    let expected = |daemon: Option<&str>| {
        let mut lines = vec![
            "$goetiaLogAcl = New-Object System.Security.AccessControl.DirectorySecurity".to_string(),
            "$goetiaLogAcl.SetOwner([System.Security.Principal.SecurityIdentifier]'S-1-5-32-544')".to_string(),
            "$goetiaLogAcl.SetAccessRuleProtection($true, $false)".to_string(),
            rule("S-1-5-18", "FullControl"),
            rule("S-1-5-32-544", "FullControl"),
        ];
        lines.extend(daemon.map(|sid| rule(sid, "Modify")));
        lines.push(r"[System.IO.Directory]::CreateDirectory('C:\logs', $goetiaLogAcl)".to_string());
        lines.push(r"[System.IO.Directory]::CreateDirectory('C:\logs\app', $goetiaLogAcl)".to_string());
        lines
    };
    let unmapped = "S-1-5-80-1-2-3-4-5";

    assert_eq!(missing_folder_statements(&folders, unmapped), expected(Some(unmapped)));
    for sid in ["S-1-5-18", "S-1-5-32-544"] {
        assert_eq!(missing_folder_statements(&folders, sid), expected(None), "{sid}");
    }
}

/// Before its service exists, a virtual account's SID has no name: the refusal names it as the install does.
#[skuld::test]
fn a_daemon_whose_account_has_no_name_yet_is_named_as_the_install_names_it(#[fixture(temp_dir)] dir: &Path) {
    let given = r"NT SERVICE\goetia-test-no-such-service";
    let virtual_sid = crate::testing::service_account_sid(given).unwrap();
    let log = make_folder(&dir.canonicalize().unwrap(), "app", "(A;OICI;0x2;;;BU)").join("app.log");

    let refused = check_log(&id(), &log, &virtual_sid, given).unwrap_err();

    let Error::FolderUnsafe { role, .. } = refused else {
        panic!("refused for its permissions: {refused:?}");
    };
    let FolderRole::DaemonLog { daemon, .. } = *role else {
        panic!("a daemon's log is refused as one: {role:?}");
    };
    assert_eq!(daemon, given);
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

    let said = missing_refusal(&log);

    assert!(
        said.contains(&format!("does not exist ({})", display_path(&root.join("a")).display())),
        "{said}"
    );
    let printed = printed_statements(&said);
    let a = display_path(&root.join("a"));
    let b = display_path(&root.join("a").join("b"));
    assert_eq!(
        printed,
        missing_folder_statements(&[a.to_str().unwrap(), b.to_str().unwrap()], &sid_display(&daemon())),
        "{said}"
    );
    assert!(!root.join("a").exists(), "the check made a folder");
}

/// The folders above the first missing one are judged as they are, and their links: a refusal of one names it and
/// prints no command, since no command for the missing folders would make the path pass.
#[skuld::test]
fn a_missing_folder_in_one_another_account_can_change_is_refused_for_that_folder(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    let loose = root.join("loose");
    let sddl = format!(
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;{})(A;;0x40000;;;BU)",
        sid_display(&daemon())
    );
    Descriptor::from_sddl(&sddl)
        .unwrap()
        .create_each(std::slice::from_ref(&loose), &Judged::Unjudged)
        .unwrap();
    let link = root.join("to-safe");
    junction(&link, &make_folder(&root, "safe", ""));
    let sddl = format!(
        "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{})(A;;0x100;;;BU)",
        sid_display(&daemon())
    );
    set_dacl(&Descriptor::from_sddl(&sddl).unwrap(), &link).unwrap();

    for (log, refused) in [
        (
            loose.join("new").join("app.log"),
            (display_path(&loose), CHANGE_PERMISSIONS_OF),
        ),
        (
            link.join("new").join("app").join("app.log"),
            (display_path(&link), RETARGET),
        ),
    ] {
        let (path, right, account) = unsafe_refusal(&log);

        assert_eq!((path, right), refused);
        assert_eq!(account, account_name(&users()));
        assert_no_statement(&check(&log).unwrap_err().report().to_string());
    }
}

#[skuld::test]
fn a_folder_that_is_a_file_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    fs::write(root.join("app"), "x").unwrap();

    let said = invalid_refusal(&root.join("app").join("app.log"));

    assert!(said.contains("not a folder"), "{said}");
}

/// A file on the way, where a missing folder would be made, is no folder to make.
#[skuld::test]
fn a_file_on_the_way_to_a_missing_folder_is_refused_with_no_folder_to_make(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    fs::write(root.join("app"), "x").unwrap();

    let said = invalid_refusal(&root.join("app").join("logs").join("app.log"));

    assert!(
        said.contains(&format!(
            "{}, which is not a folder",
            display_path(&root.join("app")).display()
        )),
        "{said}"
    );
    assert_no_statement(&said);
}

#[skuld::test]
fn a_link_at_the_logs_name_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let folder = make_folder(&dir.canonicalize().unwrap(), "app", "");
    let elsewhere = make_folder(&dir.canonicalize().unwrap(), "elsewhere", "");
    let log = folder.join("app.log");
    junction(&log, &elsewhere);

    let said = missing_refusal(&log);

    assert!(
        said.ends_with(&format!(
            "`logs: {}` is a link, which the daemon's log does not follow. Remove it, or name the file the log is to be \
             in",
            log.display()
        )),
        "{said}"
    );
}

#[skuld::test]
fn a_log_with_two_names_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let folder = make_folder(&dir.canonicalize().unwrap(), "app", "");
    let log = folder.join("app.log");
    make_file(&log);
    fs::hard_link(&log, folder.join("other-name")).unwrap();

    let said = missing_refusal(&log);

    assert!(
        said.ends_with(&format!(
            "`logs: {}` has more than one name (a hard link), so appending to it may change a file that is somewhere \
             else. Delete the extra names, or name another file",
            log.display()
        )),
        "{said}"
    );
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

/// A link on the way is retargeted, or made a plain folder, through a handle with any one of the rights to change
/// its attributes, add a file or add a folder (measured: `FSCTL_SET_REPARSE_POINT` and `FSCTL_DELETE_REPARSE_POINT`
/// on a junction and on a directory symlink).
#[skuld::test]
fn a_junction_on_the_way_that_another_account_can_retarget_is_refused(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    let safe = make_folder(&root, "safe", "");
    for mask in ["0x100", "0x2", "0x4"] {
        let link = root.join(format!("to-safe-{mask}"));
        junction(&link, &safe);
        let sddl = format!(
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{})(A;;{mask};;;BU)",
            sid_display(&daemon())
        );
        set_dacl(&Descriptor::from_sddl(&sddl).unwrap(), &link).unwrap();
        let log = link.join("app.log");

        let (path, right, account) = unsafe_refusal(&log);

        assert_eq!((path, right), (display_path(&link), RETARGET), "{mask}");
        assert_eq!(account, account_name(&users()), "{mask}");
    }
}

/// Windows does not open a path through a symlink without the directory attribute that leads to a folder
/// (measured: access denied), so no such link is on the way to a log's folder that resolves: the check fails there,
/// whatever the link's permissions, and judges nothing.
#[skuld::test]
fn a_log_through_a_file_symlink_to_a_folder_is_not_checked(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    let safe = make_folder(&root, "safe", "");
    let link = root.join("to-safe");
    std::os::windows::fs::symlink_file(display_path(&safe), &link)
        .expect("a symlink, which an unelevated account makes only with Developer Mode on");
    let sddl = format!(
        "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;{})(A;;0x100;;;BU)",
        sid_display(&daemon())
    );
    set_dacl(&Descriptor::from_sddl(&sddl).unwrap(), &link).unwrap();

    match check(&link.join("app.log")) {
        Err(Error::Os { what, path, .. }) => assert_eq!((what.as_str(), path), ("resolve", Some(link))),
        other => panic!("the folder does not resolve: {other:?}"),
    }
}

/// A drive that is not there is no folder to make.
#[skuld::test]
fn a_log_on_a_drive_that_is_not_there_is_refused_with_no_folder_to_make() {
    // SAFETY: no arguments; it returns a bitmask of the drive letters that are mapped.
    let mapped = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    let letter = (b'A'..=b'Z')
        .rev()
        .find(|letter| mapped & (1 << (letter - b'A')) == 0)
        .map(char::from)
        .expect("a drive letter that is not mapped");
    let log = PathBuf::from(format!(r"{letter}:\logs\app.log"));

    let said = missing_refusal(&log);

    assert!(
        said.ends_with(&format!(
            r"is on {letter}:\, a drive or share that is not there. Name a `logs:` path on a drive or share that is there. Or remove `logs:` to use goetia's own log"
        )),
        "{said}"
    );
    assert_no_statement(&said);
}

/// A folder that is there is found at the final path its walk resolved it to, which the check then judges.
#[skuld::test]
fn a_folder_that_is_there_is_found_at_its_final_path(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    let folder = make_folder(&root, "app", "");
    let link = root.join("to-app");
    junction(&link, &folder);

    for given in [&folder, &link] {
        match locate(given).unwrap() {
            LocateOutcome::Found(resolved) => assert_eq!(resolved, folder, "{}", given.display()),
            LocateOutcome::Missing(_) => panic!("{} is there", given.display()),
        }
    }
}

/// The folder a missing one would be made in is the final path the walk resolved the first folder that is there to.
#[skuld::test]
fn a_missing_folder_is_to_be_made_in_the_final_path_of_the_first_folder_that_is_there(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    let folder = make_folder(&root, "app", "");
    let link = root.join("to-app");
    junction(&link, &folder);
    let given = link.join("new").join("logs");

    match locate(&given).unwrap() {
        LocateOutcome::Missing(Missing::Folders {
            missing,
            above,
            above_final,
        }) => {
            assert_eq!(missing, [link.join("new").as_path(), given.as_path()]);
            assert_eq!((above, above_final), (link.as_path(), folder));
        }
        LocateOutcome::Missing(_) => panic!("{} is missing folders", given.display()),
        LocateOutcome::Found(found) => panic!("{} is not there: {}", given.display(), found.display()),
    }
}

/// A missing folder whose path is not valid Unicode cannot be printed as it is, so no statement is printed for it.
#[skuld::test]
fn a_missing_folder_whose_path_is_not_unicode_is_refused_with_no_statement(#[fixture(temp_dir)] dir: &Path) {
    use std::os::windows::ffi::OsStringExt as _;

    let root = dir.canonicalize().unwrap();
    let unpaired = std::ffi::OsString::from_wide(&[u16::from(b'x'), 0xD800]);
    let log = root.join(unpaired).join("app.log");

    let said = missing_refusal(&log);

    assert!(
        said.ends_with(
            "and goetia does not make it. Its path is not valid Unicode, so no statement can be printed to make it. \
             Name a `logs:` path that is valid Unicode. Or remove `logs:` to use goetia's own log"
        ),
        "{said}"
    );
    assert_no_statement(&said);
}

/// A missing folder's path that holds a character the report escapes (here NEL, a control character Windows allows
/// in a name) is printed escaped, as a statement cannot hold it: pasted, the escape would name another folder. So no
/// statement is printed for it.
#[skuld::test]
fn a_missing_folder_whose_path_holds_a_control_character_is_printed_escaped_with_no_statement(
    #[fixture(temp_dir)] dir: &Path,
) {
    let root = dir.canonicalize().unwrap();
    let log = root.join("a\u{85}b").join("app.log");

    let said = missing_refusal(&log);

    assert!(said.contains(r"a\u{85}b"), "{said}");
    assert!(!said.contains('\u{85}'), "{said}");
    assert!(
        said.ends_with(
            "and goetia does not make it. Its path holds a character that is escaped when printed, so no statement can \
             be printed to make it. Name a `logs:` path with no such character. Or remove `logs:` to use goetia's own log"
        ),
        "{said}"
    );
    assert_no_statement(&said);
}

/// A link on the way whose target is gone is no folder to make: the refusal names the link and makes nothing.
#[skuld::test]
fn a_dangling_junction_on_the_way_is_refused_with_no_folder_to_make(#[fixture(temp_dir)] dir: &Path) {
    let root = dir.canonicalize().unwrap();
    let gone = make_folder(&root, "gone", "");
    let link = root.join("to-gone");
    junction(&link, &gone);
    fs::remove_dir(&gone).unwrap();

    for log in [link.join("app.log"), link.join("app").join("app.log")] {
        let said = missing_refusal(&log);

        assert!(
            said.ends_with(&format!(
                "is in a folder that does not exist: {} is a link that leads to nothing, and goetia makes no folder. \
                 Remove the link, or name another `logs:` path. Or remove `logs:` to use goetia's own log",
                display_path(&link).display()
            )),
            "{said}"
        );
        assert_no_statement(&said);
    }
}

/// A folder as the entries `acl` read from it, whose entries are passed on to what is made in it.
fn folder_with(dacl: Vec<Ace>) -> ObjectSecurity {
    ObjectSecurity {
        path: PathBuf::from(r"C:\Logs\app"),
        owner: administrators(),
        protected: true,
        kind: ObjectKind::TargetFolder,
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
    let owner = creator_owner();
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
    assert!(judged(vec![allow(creator_owner(), FULL, OBJECT_INHERIT_ONLY)]).is_ok());
}

#[skuld::test]
fn an_owner_rights_entry_is_the_daemon_and_passes() {
    assert!(judged(vec![allow(owner_rights(), FULL, OBJECT_INHERIT_ONLY)]).is_ok());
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
