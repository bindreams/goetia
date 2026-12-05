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
    use crate::backend::scm::shim::acl::acl_tests::windows::junction;
    use crate::backend::scm::shim::acl::{Judged, read_path};
    use crate::backend::scm::sid::sid_display;
    use crate::backend::scm::test_support::{make_mount_point, set_dacl};
    use crate::elevation::test_support::process_user_sid;
    use crate::error::Error;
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

    /// A folder made in one goetia made (`create_dir`, which no check judged) whose parent is a link is refused,
    /// naming it, and nothing is made where it leads.
    #[skuld::test]
    fn a_folder_is_not_made_through_a_parent_that_is_a_link() {
        let target = link_target();
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        junction(&link, target.path());

        let refused = open_to_everyone().create_dir(&link.join("made")).unwrap_err();

        assert_eq!(refused.kind(), io::ErrorKind::NotADirectory, "{refused}");
        assert!(refused.to_string().contains(&link.display().to_string()), "{refused}");
        assert!(
            !target.path().join("made").exists(),
            "nothing was made where the link leads"
        );
    }

    /// The folder the check judged is reached through a link an administrator made (`%ProgramData%` moved to another
    /// volume by a junction, say): the folder is made where the link leads, as the check judged it.
    #[skuld::test]
    fn a_folder_is_made_through_a_link_to_the_folder_the_check_judged() {
        let target = link_target();
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        junction(&link, target.path());
        let judged = Judged::At(target.path().canonicalize().unwrap());

        open_to_everyone()
            .create_each(&[link.join("made"), link.join("made").join("deeper")], &judged)
            .unwrap();

        assert!(target.path().join("made").join("deeper").is_dir());
    }

    /// The parent the check judged becomes a mount point before goetia opens it, as an account that may add entries
    /// to it can make it while it is empty: it now leads elsewhere than the check judged, so it is refused, naming
    /// it, and nothing is made where it leads. Driven step by step, so no timing decides it.
    #[skuld::test]
    fn a_folder_is_not_made_in_a_parent_that_became_a_mount_point_after_it_was_judged() {
        let target = link_target();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        let judged = Judged::At(parent.canonicalize().unwrap());

        make_mount_point(&parent, target.path());
        let refused = open_to_everyone()
            .create_each(&[parent.join("made")], &judged)
            .unwrap_err();

        let Error::Os { source, .. } = &refused else {
            panic!("expected the create's error, got {refused:?}");
        };
        let source = source.downcast_ref::<io::Error>().expect("an I/O error");
        assert_eq!(source.kind(), io::ErrorKind::NotADirectory, "{source}");
        assert!(source.to_string().contains(&parent.display().to_string()), "{source}");
        assert!(
            !target.path().join("made").exists(),
            "nothing was made where the mount point leads"
        );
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
        let _restored = Restored(&parent);
        let user = sid_display(&process_user_sid());
        set_dacl(
            &Descriptor::from_sddl(&format!("D:P(A;;0x4;;;{user})")).unwrap(),
            &parent,
        )
        .unwrap();

        open_to_everyone().create_each(&[parent.join("made")], &judged).unwrap();

        assert!(parent.join("made").is_dir());
    }

    /// A parent Windows calls no directory (a symlink flagged as a directory that leads to a file, followed) keeps
    /// Windows' own words (`ERROR_DIRECTORY`): only a link refusal says the parent is a link. Making a symlink takes Developer Mode
    /// or an elevated token.
    #[skuld::test]
    fn a_parent_that_is_no_directory_is_refused_in_windows_words() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let link = dir.path().join("link");
        std::os::windows::fs::symlink_dir(&file, &link)
            .expect("creating a symlink needs Windows Developer Mode or an elevated token");

        let judged = open_to_everyone()
            .create_each(&[link.join("made")], &Judged::Unjudged)
            .unwrap_err();

        let Error::Os { source, .. } = &judged else {
            panic!("expected the create's error, got {judged:?}");
        };
        let source = source.downcast_ref::<io::Error>().expect("an I/O error");
        assert_eq!(source.raw_os_error(), Some(267), "{source}");
    }

    /// Gives this account full control of the folder again when dropped, so that its tempdir can be removed.
    struct Restored<'a>(&'a Path);

    impl Drop for Restored<'_> {
        fn drop(&mut self) {
            let user = sid_display(&process_user_sid());
            let restored =
                Descriptor::from_sddl(&format!("D:P(A;OICI;FA;;;{user})")).map(|full| set_dacl(&full, self.0));
            if !matches!(restored, Ok(Ok(()))) {
                eprintln!(
                    "warning: could not restore the permissions of {}: {restored:?}",
                    self.0.display()
                );
            }
        }
    }
}
