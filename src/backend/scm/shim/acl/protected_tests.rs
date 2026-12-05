//! `is_as_wanted` over stated tables, so these run on every host. The Windows-only tests build
//! descriptors from the SDDL strings and read them back, touching no file.

use std::path::PathBuf;

use super::*;
use crate::backend::scm::shim::acl::acl_tests::{CONTAINER_INHERIT, FULL, OBJECT_INHERIT, READ_EXECUTE, allow, users};
use crate::backend::scm::shim::acl::{ObjectKind, ObjectSecurity};
use crate::backend::scm::sid::{administrators, everyone, system};

/// What the stock shim file has, with `path` as the label an existing file is read under.
fn stock_file(path: &str) -> ObjectSecurity {
    ObjectSecurity {
        path: PathBuf::from(path),
        owner: administrators(),
        protected: true,
        kind: ObjectKind::File,
        dacl: Some(vec![
            allow(system(), FULL, 0),
            allow(administrators(), FULL, 0),
            allow(everyone(), READ_EXECUTE, 0),
        ]),
    }
}

#[skuld::test]
fn security_equal_but_for_the_path_and_the_order_of_entries_is_as_wanted() {
    let wanted = stock_file("");
    let mut actual = stock_file(r"C:\Program Files\Goetia\goetia-shim-00.exe");
    actual.dacl.as_mut().unwrap().reverse();

    assert!(is_as_wanted(&actual, &wanted));
}

#[skuld::test]
fn another_owner_is_not_as_wanted() {
    let mut actual = stock_file("");
    actual.owner = users();

    assert!(!is_as_wanted(&actual, &stock_file("")));
}

#[skuld::test]
fn a_dacl_that_inherits_is_not_as_wanted() {
    let mut actual = stock_file("");
    actual.protected = false;

    assert!(!is_as_wanted(&actual, &stock_file("")));
}

#[skuld::test]
fn an_extra_entry_is_not_as_wanted() {
    let mut actual = stock_file("");
    actual.dacl.as_mut().unwrap().push(allow(users(), 0x1, 0));

    assert!(!is_as_wanted(&actual, &stock_file("")));
}

#[skuld::test]
fn a_missing_entry_is_not_as_wanted() {
    let mut actual = stock_file("");
    actual.dacl.as_mut().unwrap().pop();

    assert!(!is_as_wanted(&actual, &stock_file("")));
}

#[skuld::test]
fn a_wider_mask_or_other_flags_are_not_as_wanted() {
    let mut wider = stock_file("");
    wider.dacl.as_mut().unwrap()[2].mask = FULL;
    let mut flagged = stock_file("");
    flagged.dacl.as_mut().unwrap()[0].flags = OBJECT_INHERIT | CONTAINER_INHERIT;

    assert!(!is_as_wanted(&wider, &stock_file("")));
    assert!(!is_as_wanted(&flagged, &stock_file("")));
}

#[skuld::test]
fn a_deny_entry_is_not_an_allow_entry() {
    let mut actual = stock_file("");
    actual.dacl.as_mut().unwrap()[2].allow = false;

    assert!(!is_as_wanted(&actual, &stock_file("")));
}

#[skuld::test]
fn a_conditional_entry_is_not_a_plain_one() {
    let mut actual = stock_file("");
    actual.dacl.as_mut().unwrap()[2].conditional = true;

    assert!(!is_as_wanted(&actual, &stock_file("")));
    // Order does not matter between a conditional entry and a plain one of the same trustee.
    let mut wanted = stock_file("");
    let dacl = wanted.dacl.as_mut().unwrap();
    dacl.push(Ace {
        conditional: true,
        ..dacl[2].clone()
    });
    let mut reversed = wanted.clone();
    reversed.dacl.as_mut().unwrap().reverse();
    assert!(is_as_wanted(&reversed, &wanted));
}

#[skuld::test]
fn a_null_dacl_is_not_as_wanted() {
    let mut actual = stock_file("");
    actual.dacl = None;

    assert!(!is_as_wanted(&actual, &stock_file("")));
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS};

    use super::super::system::created;
    use super::*;
    use crate::backend::scm::dir::Dir;
    use crate::backend::scm::dir::dir_tests::link_target;
    use crate::backend::scm::folder::{Making, ensure_as_made};
    use crate::backend::scm::shim::acl::acl_tests::windows::junction;
    use crate::backend::scm::shim::acl::system::read_chain;
    use crate::backend::scm::shim::acl::{CheckPermissions, FolderCheck, Judged, read_path, refuse_host_link};
    use crate::backend::scm::sid::sid_display;
    use crate::backend::scm::test_support::{make_mount_point, set_dacl};
    use crate::elevation::test_support::process_user_sid;
    use crate::error::Error;
    use crate::testing::cleanup;
    use crate::testing::groups::{Group, scm_group};

    const INHERIT_ONLY: u8 = 0x08;

    #[skuld::test]
    fn the_file_descriptor_is_the_spec_s_permissions() {
        let wanted = Descriptor::for_file().unwrap().wanted().unwrap();

        assert_eq!(wanted.owner, administrators());
        assert!(wanted.protected);
        assert_eq!(wanted.dacl, stock_file("").dacl);
    }

    #[skuld::test]
    fn the_folder_descriptor_is_the_same_and_inherited_by_what_is_made_in_it() {
        let wanted = Descriptor::for_folder().unwrap().wanted().unwrap();
        let inherit = OBJECT_INHERIT | CONTAINER_INHERIT;

        assert_eq!(wanted.owner, administrators());
        assert!(wanted.protected);
        assert_eq!(
            wanted.dacl,
            Some(vec![
                allow(system(), FULL, inherit),
                allow(administrators(), FULL, inherit),
                allow(everyone(), READ_EXECUTE, inherit),
            ])
        );
    }

    #[skuld::test]
    fn the_runs_descriptor_names_the_owner_and_the_principal() {
        let me = users();
        let wanted = Descriptor::for_runs(std::slice::from_ref(&me))
            .unwrap()
            .wanted()
            .unwrap();
        let inherit = OBJECT_INHERIT | CONTAINER_INHERIT;
        let mut expected = vec![
            allow(system(), FULL, inherit),
            allow(administrators(), FULL, inherit),
            // The files made in it, and the directory itself without a subdirectory, with delete-child
            // and without `DELETE` (0x1_0000) on itself; neither can set attributes or extended
            // attributes (0x110).
            allow(me.clone(), 0x13_00AF, OBJECT_INHERIT | INHERIT_ONLY),
            allow(me, 0x12_00EB, 0),
        ];

        assert_eq!(wanted.owner, administrators());
        assert!(wanted.protected);
        let mut actual = wanted.dacl.unwrap();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
    }

    /// An account change names both accounts alike, each with the entries of the one-account descriptor.
    #[skuld::test]
    fn the_runs_descriptor_gives_each_of_its_principals_the_same_entries() {
        let (first, second) = (users(), crate::backend::scm::sid::sid_from_parts(5, &[19]));
        let wanted = Descriptor::for_runs(&[first.clone(), second.clone()])
            .unwrap()
            .wanted()
            .unwrap();
        let inherit = OBJECT_INHERIT | CONTAINER_INHERIT;
        let mut expected = vec![
            allow(system(), FULL, inherit),
            allow(administrators(), FULL, inherit),
            allow(first.clone(), 0x13_00AF, OBJECT_INHERIT | INHERIT_ONLY),
            allow(first, 0x12_00EB, 0),
            allow(second.clone(), 0x13_00AF, OBJECT_INHERIT | INHERIT_ONLY),
            allow(second, 0x12_00EB, 0),
        ];

        let mut actual = wanted.dacl.unwrap();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
    }

    #[skuld::test]
    fn the_logs_descriptor_is_protected_and_names_system_and_administrators_alone() {
        let wanted = Descriptor::for_logs().unwrap().wanted().unwrap();
        let inherit = OBJECT_INHERIT | CONTAINER_INHERIT;

        assert_eq!(wanted.owner, administrators());
        assert!(wanted.protected, "nothing is inherited from %ProgramData%");
        assert_eq!(
            wanted.dacl,
            Some(vec![
                allow(system(), FULL, inherit),
                allow(administrators(), FULL, inherit)
            ])
        );
    }

    #[skuld::test]
    fn the_default_log_descriptor_names_the_owner_and_the_account_s_append_alone() {
        let account = users();
        let wanted = Descriptor::for_default_log(std::slice::from_ref(&account))
            .unwrap()
            .wanted()
            .unwrap();

        assert_eq!(wanted.owner, administrators());
        assert!(wanted.protected);
        // Append data, read attributes and synchronize: it cannot read, write data, delete, or change
        // the file's permissions or owner.
        assert_eq!(
            wanted.dacl,
            Some(vec![
                allow(system(), FULL, 0),
                allow(administrators(), FULL, 0),
                allow(account, 0x10_0084, 0)
            ])
        );
    }

    #[skuld::test]
    fn the_default_log_descriptor_refuses_bytes_that_are_not_a_sid() {
        assert!(Descriptor::for_default_log(&[vec![1, 2, 3]]).is_err());
    }

    /// An account that is changing is named beside the old one, each for append alone.
    #[skuld::test]
    fn the_default_log_descriptor_names_each_account_it_is_given() {
        let (first, second) = (users(), everyone());
        let wanted = Descriptor::for_default_log(&[first.clone(), second.clone()])
            .unwrap()
            .wanted()
            .unwrap();

        assert_eq!(
            wanted.dacl,
            Some(vec![
                allow(system(), FULL, 0),
                allow(administrators(), FULL, 0),
                allow(first, 0x10_0084, 0),
                allow(second, 0x10_0084, 0)
            ])
        );
    }

    // What the runs descriptor grants is read back from a real directory by `runs_tests`.
    #[skuld::test]
    fn the_runs_descriptor_refuses_bytes_that_are_not_a_sid() {
        assert!(Descriptor::for_runs(&[vec![1, 2, 3]]).is_err());
    }

    #[skuld::test]
    fn the_folders_to_create_are_those_below_the_first_that_exists_outermost_first() {
        let root = tempfile::tempdir().unwrap();
        let (a, b, c) = (
            root.path().join("a"),
            root.path().join("a").join("b"),
            root.path().join("a").join("b").join("c"),
        );

        assert_eq!(missing_components(&c).unwrap(), [a.clone(), b.clone(), c.clone()]);
        std::fs::create_dir(&a).unwrap();
        assert_eq!(missing_components(&c).unwrap(), [b, c]);
        assert!(missing_components(&a).unwrap().is_empty());
    }

    /// A folder found missing that exists when it is created was made by someone else in between,
    /// which goetia cannot tell from a hostile one: it is refused, not adopted.
    #[skuld::test]
    fn a_folder_that_appeared_after_it_was_found_missing_is_refused() {
        let path = Path::new(r"C:\Goetia");

        let refused = created(path, io::Error::from_raw_os_error(ERROR_ALREADY_EXISTS as i32));
        let failed = created(path, io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32));

        let Error::Step { what, source } = &refused else {
            panic!("expected a refusal, got {refused:?}");
        };
        assert!(what.contains(r"C:\Goetia") && what.contains("appeared"), "{what}");
        assert!(matches!(**source, Error::AlreadyExists { .. }), "{source:?}");
        assert!(matches!(failed, Error::Os { .. }), "{failed:?}");
    }

    /// The race itself needs a folder to appear between the two steps, which no test can arrange
    /// without a seam: the folder that "appeared" is one already in the list.
    #[skuld::test]
    fn creating_stops_at_a_folder_that_exists_and_leaves_it_alone(#[fixture(scm_group)] _group: &Group) {
        let root = tempfile::tempdir().unwrap();
        let (made, taken, after) = (
            root.path().join("made"),
            root.path().join("taken"),
            root.path().join("after"),
        );
        std::fs::create_dir(&taken).unwrap();
        std::fs::write(taken.join("theirs"), b"x").unwrap();

        let refused = Descriptor::for_folder()
            .unwrap()
            .create_each(&[made.clone(), taken.clone(), after.clone()], &Judged::Unjudged)
            .unwrap_err();

        assert!(matches!(refused, Error::Step { .. }), "{refused:?}");
        assert!(made.is_dir(), "what came before is goetia's own");
        assert!(!after.exists(), "nothing is created past the refusal");
        assert!(taken.join("theirs").is_file(), "the folder that was there is untouched");
    }

    // making a folder through a link ----------------------------------------------------------------------------------

    /// Everyone has full control, inherited; no owner is named, so an unelevated token can make it.
    fn open_to_everyone() -> Descriptor {
        Descriptor::from_sddl("D:P(A;OICI;FA;;;WD)").unwrap()
    }

    /// The folder is made in its parent with the descriptor from the start: the parent's handle, which `Dir::open`
    /// opens without `FILE_ADD_SUBDIRECTORY`, is enough to make a folder relative to it.
    #[skuld::test]
    fn a_folder_is_made_with_its_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let made = dir.path().join("made");

        open_to_everyone().create_dir(&made).unwrap();

        let read = read_path(&made).unwrap();
        assert!(made.is_dir());
        assert!(read.protected, "{read:?}");
        assert_eq!(
            read.dacl.unwrap(),
            [allow(everyone(), FULL, OBJECT_INHERIT | CONTAINER_INHERIT)]
        );
    }

    // nothing through a link nobody approved --------------------------------------------------------------------------

    /// What the folder a folder is made in is.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Parent {
        Plain,
        /// A junction the permission check accepts: an administrator's, `%ProgramData%` moved to another volume, say.
        AcceptedJunction,
        /// A junction that grants Users the rights that retarget it, which the check refuses.
        RetargetableJunction,
        /// A plain folder that an account that may add entries to it made a mount point after the judgement.
        MountPointAfterJudgement,
    }

    /// Which of the missing folders is made in the parent.
    #[derive(Debug, Clone, Copy)]
    enum Position {
        /// The first, under the check in this mode (`ensure_as_made`, which judges and then makes).
        First(CheckPermissions),
        /// A later one, which is made in the folder goetia made before it (`Descriptor::create_dir`) and is judged
        /// in no mode.
        Later,
    }

    #[derive(Debug, Clone, Copy)]
    enum Outcome {
        Made,
        /// Refused, saying this and naming the parent.
        Refused(&'static str),
    }

    /// A service host at the path goetia is to register.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Host {
        Plain,
        FileSymlink,
        DirFlaggedSymlink,
        /// A file whose link state this account cannot read: neither it nor its folder grants it a right.
        Unreadable,
    }

    /// Goetia makes a folder only in a parent that is no link, or a link the permission check judged and approved
    /// (the handle's final path is the judged one); with the check disabled, in no parent that is a link. It
    /// registers a host only if the host is no link, whatever the check's mode (`refuse_host_link` takes none), and
    /// refuses one whose link state it cannot read. Nothing is made where a refused link leads. Each row is run and
    /// every row that fails is named.
    #[skuld::test]
    fn nothing_is_made_or_registered_through_a_link_nobody_approved() {
        use CheckPermissions::{Disable, Enable};
        use Outcome::{Made, Refused};
        use Parent::{AcceptedJunction, MountPointAfterJudgement, Plain, RetargetableJunction};
        use Position::{First, Later};
        let checked = "is not the folder goetia checked";
        let unjudged = "is a link the permission check did not judge";
        let own = "is a link, which goetia did not make";
        let folders = [
            (First(Enable), Plain, Made),
            (First(Enable), AcceptedJunction, Made),
            (First(Enable), RetargetableJunction, Refused("can retarget")),
            (First(Enable), MountPointAfterJudgement, Refused(checked)),
            (First(Disable), Plain, Made),
            (First(Disable), AcceptedJunction, Refused(unjudged)),
            (First(Disable), RetargetableJunction, Refused(unjudged)),
            (First(Disable), MountPointAfterJudgement, Refused(unjudged)),
            (Later, Plain, Made),
            (Later, AcceptedJunction, Refused(own)),
            (Later, RetargetableJunction, Refused(own)),
            (Later, MountPointAfterJudgement, Refused(own)),
        ];
        let hosts = [
            (Host::Plain, true),
            (Host::FileSymlink, false),
            (Host::DirFlaggedSymlink, false),
            (Host::Unreadable, false),
        ];

        let mut failed: Vec<String> = folders
            .into_iter()
            .filter_map(|(position, parent, outcome)| {
                folder_row(position, parent, outcome).map(|why| format!("{position:?} x {parent:?}: {why}"))
            })
            .collect();
        failed.extend(
            hosts
                .into_iter()
                .filter_map(|(host, registered)| host_row(host, registered).map(|why| format!("{host:?}: {why}"))),
        );

        assert!(failed.is_empty(), "rows that failed:\n{}", failed.join("\n"));
    }

    /// What is wrong with the row, if anything.
    fn folder_row(position: Position, kind: Parent, outcome: Outcome) -> Option<String> {
        let target = link_target();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        match kind {
            Parent::Plain | Parent::MountPointAfterJudgement => std::fs::create_dir(&parent).unwrap(),
            Parent::AcceptedJunction => junction(&parent, target.path()),
            Parent::RetargetableJunction => {
                junction(&parent, target.path());
                let me = sid_display(&process_user_sid());
                let retargetable = Descriptor::from_sddl(&format!("D:P(A;;FA;;;{me})(A;;FA;;;BU)")).unwrap();
                set_dacl(&retargetable, &parent).unwrap();
            }
        }
        let after_judgement = || {
            if kind == Parent::MountPointAfterJudgement {
                make_mount_point(&parent, target.path());
            }
        };
        let made = parent.join("made");
        let (result, wanted) = match position {
            Position::First(mode) => {
                // The check's verdict is stated (an unelevated test owns every folder it makes, which the real
                // check refuses); the final path it hands on is read as the check reads it.
                let judge = |path: &Path| -> crate::error::Result<Judged> {
                    let judged = match (mode, kind) {
                        (CheckPermissions::Enable, Parent::RetargetableJunction) => {
                            return Err(Error::FolderUnsafe {
                                path: parent.clone(),
                                account: "Users".into(),
                                right: "retarget",
                                role: Box::new(crate::error::FolderRole::Shim),
                            });
                        }
                        (CheckPermissions::Enable, _) => Judged::At(read_chain(path)?.1),
                        (CheckPermissions::Disable, _) => FolderCheck::new(mode).judge(path)?,
                    };
                    after_judgement();
                    Ok(judged)
                };
                let wanted = made.join("deeper");
                let result = ensure_as_made(&wanted, &open_to_everyone(), Making::Make, &judge).map(drop);
                (result.map_err(|e| said(&e)), wanted)
            }
            Position::Later => {
                after_judgement();
                (open_to_everyone().create_dir(&made).map_err(|e| said(&e)), made.clone())
            }
        };
        match (outcome, result) {
            (Outcome::Made, Ok(())) if wanted.is_dir() => None,
            (Outcome::Made, Ok(())) => Some(format!("{} was not made", wanted.display())),
            (Outcome::Made, Err(e)) => Some(format!("refused: {e}")),
            (Outcome::Refused(_), Ok(())) => Some("made".into()),
            (Outcome::Refused(phrase), Err(e)) => {
                let named = e.contains(&parent.display().to_string()) && e.contains(phrase);
                let untouched = !made.exists() && std::fs::read_dir(target.path()).unwrap().count() == 1;
                match (named, untouched) {
                    (true, true) => None,
                    (false, _) => Some(format!("refused without naming the parent and saying {phrase:?}: {e}")),
                    (true, false) => Some("refused, but something was made".into()),
                }
            }
        }
    }

    /// What is wrong with the row, if anything: a host is either `registered` (it passes the link refusal) or refused.
    fn host_row(kind: Host, registered: bool) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.exe");
        std::fs::write(&real, b"MZ").unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let host = folder.join("host.exe");
        let mut _restored = None;
        let symlink_error = "creating a symlink needs Windows Developer Mode or an elevated token";
        match kind {
            Host::Plain => std::fs::write(&host, b"MZ").unwrap(),
            Host::FileSymlink => std::os::windows::fs::symlink_file(&real, &host).expect(symlink_error),
            Host::DirFlaggedSymlink => std::os::windows::fs::symlink_dir(&real, &host).expect(symlink_error),
            Host::Unreadable => {
                std::fs::write(&host, b"MZ").unwrap();
                _restored = Some((Restored::new(&folder), Restored::new(&host)));
                let nothing = Descriptor::from_sddl("D:P").unwrap();
                set_dacl(&nothing, &host).unwrap();
                set_dacl(&nothing, &folder).unwrap();
            }
        }

        match (registered, refuse_host_link(&host)) {
            (true, Ok(())) => None,
            (true, Err(e)) => Some(format!("refused: {e}")),
            (false, Ok(())) => Some("let through".into()),
            (false, Err(Error::ShimHostLink { path })) if path == host => None,
            (false, Err(Error::Os { path: Some(path), .. })) if kind == Host::Unreadable && path == host => None,
            (false, Err(e)) => Some(format!("refused for another reason: {e:?}")),
        }
    }

    /// `error` and each error beneath it, as a person reads them.
    fn said(error: &(dyn std::error::Error + 'static)) -> String {
        std::iter::successors(Some(error), |e| e.source())
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(": ")
    }

    /// The parent becomes a mount point after goetia opened it and before the folder is made in it: the folder is
    /// refused as made through a link, and nothing is made where the mount point leads. Driven step by step, so no
    /// timing decides it.
    #[skuld::test]
    fn a_folder_is_not_made_in_a_parent_that_becomes_a_mount_point_while_it_is_held() {
        let target = link_target();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        let held = Dir::open_to_make_in(&parent, &Judged::At(parent.canonicalize().unwrap())).unwrap();

        make_mount_point(&parent, target.path());
        let refused = open_to_everyone()
            .create_in(&held, std::ffi::OsStr::new("made"))
            .unwrap_err();

        assert_eq!(refused.kind(), io::ErrorKind::NotADirectory, "{refused}");
        assert!(refused.to_string().contains(&parent.display().to_string()), "{refused}");
        assert!(
            !target.path().join("made").exists(),
            "nothing was made where the mount point leads"
        );
    }

    /// A parent that grants this account only the right to add a folder (as `C:\` grants Authenticated Users) is
    /// enough: the parent's handle asks for no right of its own.
    #[skuld::test]
    fn a_folder_is_made_in_a_parent_that_grants_only_the_right_to_add_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        let judged = Judged::At(parent.canonicalize().unwrap());
        let _restored = Restored::new(&parent);
        let user = sid_display(&process_user_sid());
        set_dacl(
            &Descriptor::from_sddl(&format!("D:P(A;;0x4;;;{user})")).unwrap(),
            &parent,
        )
        .unwrap();

        open_to_everyone().create_each(&[parent.join("made")], &judged).unwrap();

        assert!(parent.join("made").is_dir());
    }

    /// A parent Windows calls no directory (a symlink flagged as a directory that leads to a file, followed as the
    /// check judged it) keeps Windows' own words (`ERROR_DIRECTORY`): only a link refusal says the parent is a link.
    /// Making a symlink takes Developer Mode or an elevated token.
    #[skuld::test]
    fn a_parent_that_is_no_directory_is_refused_in_windows_words() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let link = dir.path().join("link");
        std::os::windows::fs::symlink_dir(&file, &link)
            .expect("creating a symlink needs Windows Developer Mode or an elevated token");

        let judged = open_to_everyone()
            .create_each(&[link.join("made")], &Judged::At(file.canonicalize().unwrap()))
            .unwrap_err();

        let Error::Os { source, .. } = &judged else {
            panic!("expected the create's error, got {judged:?}");
        };
        let source = source.downcast_ref::<io::Error>().expect("an I/O error");
        assert_eq!(source.raw_os_error(), Some(267), "{source}");
    }

    /// Gives this account full control of a folder or file again when dropped, so that its tempdir can be removed,
    /// through a handle opened when it is made, before anything takes this account's rights away.
    struct Restored(std::fs::File);

    impl Restored {
        fn new(path: &Path) -> Self {
            use std::os::windows::fs::OpenOptionsExt as _;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, READ_CONTROL, WRITE_DAC,
            };

            let file = std::fs::OpenOptions::new()
                .access_mode(WRITE_DAC | READ_CONTROL)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
                .unwrap();
            Self(file)
        }
    }

    impl Drop for Restored {
        fn drop(&mut self) {
            let user = sid_display(&process_user_sid());
            cleanup::warn_left_behind(cleanup::retrying(|| {
                match Descriptor::from_sddl(&format!("D:P(A;OICI;FA;;;{user})")).map(|full| full.set_dacl_of(&self.0)) {
                    Ok(Ok(())) => None,
                    failed => Some(format!("restore the permissions of a test folder or file: {failed:?}")),
                }
            }));
        }
    }
}
