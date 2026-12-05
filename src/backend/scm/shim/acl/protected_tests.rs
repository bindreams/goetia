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

    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_CANT_RESOLVE_FILENAME};
    use windows_sys::Win32::Security::{DISABLE_MAX_PRIVILEGE, TOKEN_IMPERSONATE, TOKEN_QUERY};

    use super::super::system::appeared;
    use super::*;
    use crate::backend::scm::dir::ParentDir;
    use crate::backend::scm::dir::dir_tests::link_target;
    use crate::backend::scm::folder::{Making, ensure_as_made};
    use crate::backend::scm::shim::acl::acl_tests::windows::junction;
    use crate::backend::scm::shim::acl::system::read_chain;
    use crate::backend::scm::shim::acl::{
        CheckPermissions, FolderCheck, Judged, display_path, read_path, refuse_host_link,
    };
    use crate::backend::scm::sid::sid_display;
    use crate::backend::scm::test_support::{NarrowedDacl, make_mount_point};
    use crate::elevation::test_support::{ThreadTokenReset, process_user_sid, restricted_token_copy};
    use crate::error::{Error, OwnFolderKind};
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

        let refused = appeared(Error::AlreadyExists {
            path: path.to_path_buf(),
        });
        let failed = appeared(Error::os_at(
            "create",
            path,
            io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32),
        ));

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

    /// The folder is made in its parent with the descriptor from the start, relative to the parent's handle, which
    /// `ParentDir::open_own` opens without `FILE_ADD_SUBDIRECTORY`.
    #[skuld::test]
    fn a_folder_is_made_with_its_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let made = dir.path().join("made");

        open_to_everyone().create_in_made(&made).unwrap();

        let read = read_path(&made).unwrap();
        assert!(made.is_dir());
        assert!(read.protected, "{read:?}");
        assert_eq!(
            read.dacl.unwrap(),
            [allow(everyone(), FULL, OBJECT_INHERIT | CONTAINER_INHERIT)]
        );
    }

    // through a link --------------------------------------------------------------------------------------------------

    /// What making a symlink takes, which a row that cannot make one says.
    const SYMLINK_NEEDS: &str = "creating a symlink needs Windows Developer Mode or an elevated token";

    /// What the folder a folder is made in is.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Parent {
        Plain,
        /// A junction the permission check accepts: an administrator's, `%ProgramData%` moved to another volume, say.
        Junction,
        /// A symlink flagged as a directory, to a folder, which the check accepts as it does a junction.
        DirSymlink,
        /// A plain folder that an account that may add entries to it made a mount point after the judgement.
        MountPointAfterJudgement,
        /// A junction the check accepts, which an account retargeted to another folder after the judgement.
        JunctionRetargetedAfterJudgement,
    }

    /// Which of the missing folders is made in the parent.
    #[derive(Debug, Clone, Copy)]
    enum Position {
        /// The first, under the check in this mode (`ensure_as_made`, which judges and then makes).
        First(CheckPermissions),
        /// A later one, which is made in the folder goetia made before it (`Descriptor::create_in_made`) and is judged
        /// in no mode.
        Later,
    }

    #[derive(Debug, Clone, Copy)]
    enum Outcome {
        Made,
        /// Made where the parent, a link, leads.
        MadeWhereItLeads,
        /// Refused for this, naming the parent, with nothing made where the parent leads or led.
        Refused(Refusal),
    }

    #[derive(Debug, Clone, Copy)]
    enum Refusal {
        /// Not the folder the check judged ([`Error::FolderNotAsJudged`]).
        Checked,
        /// A link where goetia made a folder ([`Error::OwnFolderLink`]).
        Own,
    }

    /// Goetia makes the first missing folder of a path through the links the permission check judged and approved
    /// (the handle's final path is the judged one) and, with the check disabled, where the path leads, links
    /// included: the caller vouches for them. It makes every later folder in the one it made before, never through a
    /// link.
    ///
    /// Under `Enable` the verdict is stated (an unelevated test owns every folder it makes, which the real check
    /// refuses) and the final path it hands on is read as the check reads it. That the check refuses a link another
    /// account can retarget is `acl_tests::a_link_on_the_way_to_the_shims_own_folders_refuses_the_rights_that_retarget_it`
    /// (the verdict) and `log_tests::a_junction_on_the_way_that_another_account_can_retarget_is_refused` (a real
    /// junction, read).
    #[skuld::test]
    fn a_folder_is_made_through_a_link_only_as_the_check_judged_it_or_with_the_check_off() {
        use CheckPermissions::{Disable, Enable};
        use Outcome::{Made, MadeWhereItLeads, Refused};
        use Parent::{DirSymlink, Junction, JunctionRetargetedAfterJudgement, MountPointAfterJudgement, Plain};
        use Position::{First, Later};
        use Refusal::{Checked, Own};
        let rows = [
            (First(Enable), Plain, Made),
            (First(Enable), Junction, MadeWhereItLeads),
            (First(Enable), DirSymlink, MadeWhereItLeads),
            (First(Enable), MountPointAfterJudgement, Refused(Checked)),
            (First(Enable), JunctionRetargetedAfterJudgement, Refused(Checked)),
            (First(Disable), Plain, Made),
            (First(Disable), Junction, MadeWhereItLeads),
            (First(Disable), DirSymlink, MadeWhereItLeads),
            (First(Disable), MountPointAfterJudgement, MadeWhereItLeads),
            (Later, Plain, Made),
            (Later, Junction, Refused(Own)),
            (Later, DirSymlink, Refused(Own)),
            (Later, MountPointAfterJudgement, Refused(Own)),
        ];

        let failed: Vec<String> = rows
            .into_iter()
            .filter_map(|(position, parent, outcome)| {
                folder_row(position, parent, outcome).map(|why| format!("{position:?} x {parent:?}: {why}"))
            })
            .collect();

        assert!(failed.is_empty(), "rows that failed:\n{}", failed.join("\n"));
    }

    /// What is wrong with the row, if anything.
    fn folder_row(position: Position, kind: Parent, outcome: Outcome) -> Option<String> {
        let (target, retargeted) = (link_target(), link_target());
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        match kind {
            Parent::Plain | Parent::MountPointAfterJudgement => std::fs::create_dir(&parent).unwrap(),
            Parent::Junction | Parent::JunctionRetargetedAfterJudgement => junction(&parent, target.path()),
            Parent::DirSymlink => {
                if let Err(e) = std::os::windows::fs::symlink_dir(target.path(), &parent) {
                    return Some(format!("{SYMLINK_NEEDS}: {e}"));
                }
            }
        }
        let checked_at = display_path(&parent.canonicalize().unwrap());
        let after_judgement = || match kind {
            Parent::MountPointAfterJudgement => make_mount_point(&parent, target.path()),
            Parent::JunctionRetargetedAfterJudgement => make_mount_point(&parent, retargeted.path()),
            Parent::Plain | Parent::Junction | Parent::DirSymlink => {}
        };
        let made = parent.join("made");
        let (result, wanted) = match position {
            Position::First(mode) => {
                let judge = |path: &Path| -> crate::error::Result<Judged> {
                    let judged = match mode {
                        CheckPermissions::Enable => Judged::At(read_chain(path)?.1),
                        CheckPermissions::Disable => FolderCheck::new(mode).judge(path)?,
                    };
                    after_judgement();
                    Ok(judged)
                };
                let wanted = made.join("deeper");
                let result = ensure_as_made(&wanted, &open_to_everyone(), Making::Make, &judge).map(drop);
                (result, wanted)
            }
            Position::Later => {
                after_judgement();
                (open_to_everyone().create_in_made(&made), made.clone())
            }
        };
        let led_to = target.path().join("made");
        match (outcome, result) {
            (Outcome::Made, Ok(())) if wanted.is_dir() && !led_to.exists() => None,
            (Outcome::MadeWhereItLeads, Ok(())) if wanted.is_dir() && led_to.is_dir() => None,
            (Outcome::Made | Outcome::MadeWhereItLeads, Ok(())) => Some(format!(
                "made, but {} is a folder: {}, and where the parent leads: {}",
                wanted.display(),
                wanted.is_dir(),
                led_to.is_dir()
            )),
            (Outcome::Made | Outcome::MadeWhereItLeads, Err(e)) => Some(format!("refused: {}", said(&e))),
            (Outcome::Refused(_), Ok(())) => Some("made".into()),
            (Outcome::Refused(why), Err(e)) => {
                let named = match (why, &e) {
                    (Refusal::Checked, Error::FolderNotAsJudged { path, judged }) => {
                        *path == parent && *judged == checked_at
                    }
                    (
                        Refusal::Own,
                        Error::OwnFolderLink {
                            path,
                            kind: OwnFolderKind::JustMade,
                        },
                    ) => *path == parent,
                    _ => false,
                };
                let untouched = !made.exists()
                    && [&target, &retargeted]
                        .iter()
                        .all(|target| std::fs::read_dir(target.path()).unwrap().count() == 1);
                match (named, untouched) {
                    (true, true) => None,
                    (false, _) => Some(format!("refused, but not as {why:?} naming the parent: {e:?}")),
                    (true, false) => Some("refused, but something was made".into()),
                }
            }
        }
    }

    /// A service host at the path goetia is to register.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Host {
        Plain,
        /// A plain file, named through a junction to its folder.
        InJunctionedFolder,
        FileSymlink,
        DirFlaggedSymlink,
        /// Nothing, which the provider should have placed.
        Missing,
        /// A name in a folder that is not there: the path, not the host, is what is missing.
        InMissingFolder,
        /// A file whose link state this account cannot read: neither it nor its folder grants it a right.
        Unreadable,
        /// A file that grants this account every right but reading its permissions.
        PermissionsUnreadable,
    }

    /// Goetia registers a host only if it is there and no link, whatever the check's mode (`refuse_host_link` takes
    /// none), and refuses one whose link state it cannot read; reading that state takes no right to read the host's
    /// permissions. A link on the way to the host's folder is the check's to judge, not this refusal's.
    #[skuld::test]
    fn a_host_is_registered_only_if_it_reads_as_no_link() {
        let rows = [
            (Host::Plain, true),
            (Host::InJunctionedFolder, true),
            (Host::FileSymlink, false),
            (Host::DirFlaggedSymlink, false),
            (Host::Missing, false),
            (Host::InMissingFolder, false),
            (Host::Unreadable, false),
            (Host::PermissionsUnreadable, true),
        ];

        let failed: Vec<String> = rows
            .into_iter()
            .filter_map(|(host, registered)| host_row(host, registered).map(|why| format!("{host:?}: {why}")))
            .collect();

        assert!(failed.is_empty(), "rows that failed:\n{}", failed.join("\n"));
    }

    /// What is wrong with the row, if anything: a host is either `registered` (it passes the link refusal) or refused.
    fn host_row(kind: Host, registered: bool) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.exe");
        std::fs::write(&real, b"MZ").unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let mut host = folder.join("host.exe");
        let mut _narrowed = Vec::new();
        match kind {
            Host::Plain => std::fs::write(&host, b"MZ").unwrap(),
            Host::InJunctionedFolder => {
                std::fs::write(&host, b"MZ").unwrap();
                let through = dir.path().join("through");
                junction(&through, &folder);
                host = through.join("host.exe");
            }
            Host::FileSymlink | Host::DirFlaggedSymlink => {
                let made = if kind == Host::FileSymlink {
                    std::os::windows::fs::symlink_file(&real, &host)
                } else {
                    std::os::windows::fs::symlink_dir(&real, &host)
                };
                if let Err(e) = made {
                    return Some(format!("{SYMLINK_NEEDS}: {e}"));
                }
            }
            Host::Missing => {}
            Host::InMissingFolder => host = dir.path().join("absent").join("host.exe"),
            Host::Unreadable => {
                std::fs::write(&host, b"MZ").unwrap();
                _narrowed.push(NarrowedDacl::new(&host, "D:P"));
                _narrowed.push(NarrowedDacl::new(&folder, "D:P"));
            }
            Host::PermissionsUnreadable => {
                std::fs::write(&host, b"MZ").unwrap();
                // Full control but `READ_CONTROL`, to `OWNER RIGHTS`, which replaces what the owner (this account, or
                // Administrators when elevated) may do.
                _narrowed.push(NarrowedDacl::new(&host, "D:P(A;;0x1D01FF;;;OW)"));
            }
        }

        let refused = {
            // An elevated token's `SeBackupPrivilege` opens a file with backup semantics whatever its permissions, so
            // the unreadable host is read as an unelevated account reads it: by this token with its privileges removed.
            let _unelevated = (kind == Host::Unreadable).then(|| {
                ThreadTokenReset::impersonate(&restricted_token_copy(
                    DISABLE_MAX_PRIVILEGE,
                    &mut [],
                    TOKEN_QUERY | TOKEN_IMPERSONATE,
                ))
            });
            refuse_host_link(&host)
        };
        match (registered, refused) {
            (true, Ok(())) => None,
            (true, Err(e)) => Some(format!("refused: {}", said(&e))),
            (false, Ok(())) => Some("let through".into()),
            (false, Err(Error::ShimHostLink { path })) if path == host => None,
            (false, Err(Error::ShimHostMissing { path })) if kind == Host::Missing && path == host => None,
            (false, Err(Error::Os { path: Some(path), .. }))
                if matches!(kind, Host::Unreadable | Host::InMissingFolder) && path == host =>
            {
                None
            }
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

    /// The parent becomes a mount point after goetia opened it and before the folder is made in it: nothing is made
    /// where the mount point leads. A parent the check judged is refused as not the folder it judged; with nothing
    /// judged, the caller vouched for the folder and the refusal is Windows' own (`ERROR_CANT_RESOLVE_FILENAME`).
    /// Driven step by step, so no timing decides it.
    #[skuld::test]
    fn a_folder_is_not_made_in_a_parent_that_becomes_a_mount_point_while_it_is_held() {
        for judge in [true, false] {
            let target = link_target();
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().join("parent");
            std::fs::create_dir(&parent).unwrap();
            let judged = if judge {
                Judged::At(parent.canonicalize().unwrap())
            } else {
                Judged::Unjudged
            };
            let held = ParentDir::open_judged(&parent, &judged).unwrap();

            make_mount_point(&parent, target.path());
            let refused = held
                .create(std::ffi::OsStr::new("made"), &open_to_everyone())
                .unwrap_err();

            if judge {
                assert!(
                    matches!(&refused, Error::FolderNotAsJudged { path, .. } if *path == parent),
                    "{refused:?}"
                );
            } else {
                assert_eq!(
                    refused.raw_os_error(),
                    Some(ERROR_CANT_RESOLVE_FILENAME as i32),
                    "{refused:?}"
                );
            }
            assert!(
                !target.path().join("made").exists(),
                "{judged:?}: nothing was made where the mount point leads"
            );
        }
    }

    /// A parent that grants this account only the right to add a folder (as `C:\` grants Authenticated Users) is
    /// enough: the parent's handle asks for no right of its own.
    #[skuld::test]
    fn a_folder_is_made_in_a_parent_that_grants_only_the_right_to_add_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        let judged = Judged::At(parent.canonicalize().unwrap());
        let user = sid_display(&process_user_sid());
        let _narrowed = NarrowedDacl::new(&parent, &format!("D:P(A;;0x4;;;{user})"));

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
        std::os::windows::fs::symlink_dir(&file, &link).expect(SYMLINK_NEEDS);

        let judged = open_to_everyone()
            .create_each(&[link.join("made")], &Judged::At(file.canonicalize().unwrap()))
            .unwrap_err();

        let Error::Os { source, .. } = &judged else {
            panic!("expected the create's error, got {judged:?}");
        };
        let source = source.downcast_ref::<io::Error>().expect("an I/O error");
        assert_eq!(source.raw_os_error(), Some(267), "{source}");
    }
}
