use std::path::PathBuf;

use super::*;
use crate::backend::scm::shim::acl::ObjectKind;
use crate::backend::scm::shim::acl::acl_tests::{CONTAINER_INHERIT, FULL, OBJECT_INHERIT, READ_EXECUTE, allow, users};
use crate::backend::scm::shim::acl::protected::is_as_wanted;
use crate::backend::scm::sid::{administrators, creator_owner, everyone, system};

const ALL: u8 = OBJECT_INHERIT | CONTAINER_INHERIT;
const ONE_LEVEL: u8 = 0x04;
const INHERIT_ONLY: u8 = 0x08;
const INHERITED: u8 = 0x10;

fn name(sid: &Sid) -> String {
    [
        (system(), "SYSTEM"),
        (administrators(), "Administrators"),
        (everyone(), "Everyone"),
        (users(), "Users"),
        (creator_owner(), "CREATOR OWNER"),
    ]
    .into_iter()
    .find_map(|(known, name)| (known == *sid).then(|| name.to_string()))
    .unwrap_or_else(|| panic!("no name for {sid:?}"))
}

/// `Goetia` as goetia makes it.
fn made() -> ObjectSecurity {
    ObjectSecurity {
        path: PathBuf::new(),
        owner: administrators(),
        protected: true,
        kind: ObjectKind::Folder,
        dacl: Some(vec![
            allow(system(), FULL, ALL),
            allow(administrators(), FULL, ALL),
            allow(everyone(), READ_EXECUTE, ALL),
        ]),
    }
}

fn made_and(ace: Ace) -> ObjectSecurity {
    let mut folder = made();
    folder.dacl.as_mut().unwrap().push(ace);
    folder
}

fn said(actual: &ObjectSecurity) -> Vec<String> {
    assert!(!is_as_wanted(actual, &made()));
    differences(actual, &[], &made(), name)
}

#[skuld::test]
fn nothing_differs_of_a_folder_as_made() {
    let mut folder = made();
    folder.dacl.as_mut().unwrap().reverse();

    assert_eq!(differences(&folder, &[], &made(), name), Vec::<String>::new());
}

/// `Goetia` as 0.4.0 made it in a stock `%ProgramData%`: owned by Administrators, everything else inherited.
#[skuld::test]
fn a_folder_goetia_0_4_0_made_differs_by_what_program_data_passes_on() {
    let folder = ObjectSecurity {
        protected: false,
        dacl: Some(vec![
            allow(system(), FULL, ALL | INHERITED),
            allow(administrators(), FULL, ALL | INHERITED),
            allow(creator_owner(), 0x1000_0000, ALL | INHERIT_ONLY | INHERITED),
            allow(users(), READ_EXECUTE, ALL | INHERITED),
            allow(users(), 0x116, CONTAINER_INHERIT | INHERITED),
        ]),
        ..made()
    };

    assert_eq!(
        said(&folder),
        [
            "inheritance is on: the folder takes permissions from the folder it is in; goetia turns that off",
            "should not be there: CREATOR OWNER allowed: full control (everything in it, not the folder itself)",
            "should not be there: Users allowed: read and execute (this folder and everything in it)",
            "should not be there: Users allowed: create files, create folders, write extended attributes, write \
             attributes (this folder and the folders in it)",
            "missing: Everyone allowed: read and execute (this folder and everything in it)",
        ]
    );
}

#[skuld::test]
fn the_owner_is_named_with_the_one_goetia_sets() {
    let folder = ObjectSecurity {
        owner: users(),
        ..made()
    };

    assert_eq!(said(&folder), ["owner: Users; goetia sets Administrators"]);
}

#[skuld::test]
fn inheritance_that_adds_nothing_is_still_said() {
    let folder = ObjectSecurity {
        protected: false,
        ..made()
    };

    assert_eq!(
        said(&folder),
        ["inheritance is on: the folder takes permissions from the folder it is in; goetia turns that off"]
    );
}

/// Inheritance turned off with an entry still marked as inherited, which another program can leave.
#[skuld::test]
fn an_entry_marked_as_inherited_where_inheritance_is_off_is_said() {
    let mut folder = made();
    folder.dacl.as_mut().unwrap()[0].flags |= INHERITED;

    assert_eq!(
        said(&folder),
        ["some permissions are marked as inherited; goetia sets each on the folder itself"]
    );
}

#[skuld::test]
fn no_permission_list_is_full_control_for_everyone() {
    let folder = ObjectSecurity { dacl: None, ..made() };

    assert_eq!(
        said(&folder),
        ["the folder has no permission list, so every account has full control"]
    );
}

/// An entry is compared as many times as it is there.
#[skuld::test]
fn an_entry_that_is_there_twice_is_one_too_many() {
    let folder = made_and(allow(system(), FULL, ALL));

    assert_eq!(
        said(&folder),
        ["should not be there: SYSTEM allowed: full control (this folder and everything in it)"]
    );
}

#[skuld::test]
fn an_entry_says_its_rights_in_words() {
    for (mask, words) in [
        (FULL, "full control"),
        (0x13_01BF, "modify"),
        (READ_EXECUTE, "read and execute"),
        (FILE_GENERIC_READ, "read"),
        (0x8000_0000, "read"),
        (0x1, "list the folder"),
        (READ_EXECUTE | 0x2, "read and execute, create files"),
        (
            0xD_0040,
            "delete what is in it, delete, change permissions, take ownership",
        ),
        (0x10_0000, "synchronize"),
        (0x200, "other rights (0x200)"),
        (0, "nothing"),
    ] {
        assert_eq!(
            said(&made_and(allow(users(), mask, 0))),
            [format!(
                "should not be there: Users allowed: {words} (this folder only)"
            )],
            "{mask:#x}"
        );
    }
}

#[skuld::test]
fn an_entry_says_what_it_reaches() {
    for (flags, reach) in [
        (0, "this folder only"),
        (ALL, "this folder and everything in it"),
        (OBJECT_INHERIT, "this folder and the files in it"),
        (CONTAINER_INHERIT, "this folder and the folders in it"),
        (ALL | INHERIT_ONLY, "everything in it, not the folder itself"),
        (OBJECT_INHERIT | INHERIT_ONLY, "the files in it, not the folder itself"),
        (
            CONTAINER_INHERIT | INHERIT_ONLY,
            "the folders in it, not the folder itself",
        ),
        (INHERIT_ONLY, "nothing"),
        (ALL | ONE_LEVEL, "this folder and everything in it, one level down"),
    ] {
        assert_eq!(
            said(&made_and(allow(users(), FULL, flags))),
            [format!("should not be there: Users allowed: full control ({reach})")],
            "{flags:#x}"
        );
    }
}

#[skuld::test]
fn a_deny_entry_and_a_conditional_one_say_so() {
    let conditional = Ace {
        conditional: true,
        ..allow(users(), FULL, 0)
    };
    assert_eq!(
        said(&made_and(conditional)),
        ["should not be there: Users allowed, under a condition: full control (this folder only)"]
    );

    let deny = Ace {
        allow: false,
        ..allow(users(), 0x2, 0)
    };
    assert_eq!(
        said(&made_and(deny)),
        ["should not be there: Users denied: create files (this folder only)"]
    );
}

/// Each is listed beside what else differs, a kind as often as it is there.
#[skuld::test]
fn an_entry_of_an_unknown_kind_is_said_with_the_rest() {
    let mut folder = made_and(allow(users(), FULL, 0));
    folder.dacl.as_mut().unwrap().remove(0);

    assert_eq!(
        differences(&folder, &[5, 17, 5], &made(), name),
        [
            "should not be there: Users allowed: full control (this folder only)",
            "should not be there: an entry of a kind goetia does not know (type 5)",
            "should not be there: an entry of a kind goetia does not know (type 17)",
            "should not be there: an entry of a kind goetia does not know (type 5)",
            "missing: SYSTEM allowed: full control (this folder and everything in it)",
        ]
    );
    assert_eq!(
        differences(&made(), &[5], &made(), name),
        ["should not be there: an entry of a kind goetia does not know (type 5)"]
    );
}

/// `logs` as goetia makes it: nothing for Everyone.
fn logs_made() -> ObjectSecurity {
    let mut logs = made();
    logs.dacl.as_mut().unwrap().pop();
    logs
}

/// What `logs` passes to the files in it, for each way it is found, against what goetia's own passes.
#[skuld::test]
fn files_inherit_otherwise_where_an_entry_for_them_differs() {
    let inherited = |mut folder: ObjectSecurity| {
        folder.protected = false;
        for ace in folder.dacl.iter_mut().flatten() {
            ace.flags |= INHERITED;
        }
        folder
    };
    let with = |ace: Ace| {
        let mut logs = logs_made();
        logs.dacl.as_mut().unwrap().push(ace);
        logs
    };
    let mut owned_by_users = logs_made();
    owned_by_users.owner = users();
    let mut no_dacl = logs_made();
    no_dacl.dacl = None;
    let mut only_system = logs_made();
    only_system.dacl.as_mut().unwrap().pop();

    for (case, logs, otherwise) in [
        ("as made", logs_made(), false),
        ("another owner", owned_by_users, false),
        ("the same entries, inherited", inherited(logs_made()), false),
        (
            "goetia 0.3's",
            inherited(with(allow(creator_owner(), FULL, ALL | INHERIT_ONLY))),
            true,
        ),
        ("goetia 0.3's, once `Goetia` is mended", inherited(made()), true),
        ("an entry of its own", with(allow(users(), FULL, ALL)), true),
        (
            "an entry files alone inherit",
            with(allow(users(), FULL, OBJECT_INHERIT)),
            true,
        ),
        ("an entry of the folder alone", with(allow(users(), FULL, 0)), false),
        (
            "an entry folders alone inherit",
            with(allow(users(), FULL, CONTAINER_INHERIT)),
            false,
        ),
        ("an entry missing", only_system, true),
        ("no permission list", no_dacl, true),
    ] {
        assert_eq!(files_inherit_otherwise(&logs, &[], &logs_made()), otherwise, "{case}");
    }
    assert!(
        files_inherit_otherwise(&logs_made(), &[5], &logs_made()),
        "an entry of a kind goetia does not know"
    );
}
