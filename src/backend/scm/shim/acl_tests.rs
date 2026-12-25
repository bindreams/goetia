//! `verdict` over stock and doctored tables: plain data, so these run on every host. The
//! Windows-only tests read a temp directory this test created and nothing else.

use super::*;
use crate::backend::scm::sid::sid_from_parts;

// Access masks, spelled out as `icacls` prints them: (F), (M), (RX).
pub(super) const FULL: u32 = FILE_ALL_ACCESS;
const MODIFY: u32 = 0x13_01BF;
/// `icacls` (RX), which is not `FILE_GENERIC_EXECUTE` alone.
pub(super) const READ_EXECUTE: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
const GENERIC_READ_EXECUTE: u32 = GENERIC_READ | GENERIC_EXECUTE;
const FILE_WRITE_EA: u32 = 0x10;

// ACE flags.
pub(super) const OBJECT_INHERIT: u8 = 0x01;
pub(super) const CONTAINER_INHERIT: u8 = 0x02;
const INHERIT_ONLY: u8 = INHERIT_ONLY_ACE;
const OI_CI: u8 = OBJECT_INHERIT | CONTAINER_INHERIT;
const OI_CI_IO: u8 = OI_CI | INHERIT_ONLY;

pub(super) fn users() -> Sid {
    sid_from_parts(5, &[32, 545])
}
fn creator_owner() -> Sid {
    sid_from_parts(3, &[0])
}
fn authenticated_users() -> Sid {
    sid_from_parts(5, &[11])
}
fn application_packages() -> Sid {
    sid_from_parts(15, &[2, 1])
}

pub(super) fn allow(trustee: Sid, mask: u32, flags: u8) -> Ace {
    Ace {
        trustee,
        mask,
        flags,
        allow: true,
        conditional: false,
    }
}
fn deny(trustee: Sid, mask: u32, flags: u8) -> Ace {
    Ace {
        trustee,
        mask,
        flags,
        allow: false,
        conditional: false,
    }
}
fn object(path: &str, owner: Sid, dacl: Vec<Ace>) -> ObjectSecurity {
    ObjectSecurity {
        path: PathBuf::from(path),
        owner,
        protected: false,
        kind: ObjectKind::Folder,
        dacl: Some(dacl),
    }
}

/// `object`, as a file.
fn file(path: &str, owner: Sid, dacl: Vec<Ace>) -> ObjectSecurity {
    ObjectSecurity {
        kind: ObjectKind::File,
        ..object(path, owner, dacl)
    }
}

/// `object`, as the folder goetia writes into: the folder a chain's target is or is in, or a daemon's own log's.
fn target_folder(path: &str, owner: Sid, dacl: Vec<Ace>) -> ObjectSecurity {
    ObjectSecurity {
        kind: ObjectKind::TargetFolder,
        ..object(path, owner, dacl)
    }
}

/// The account a test daemon runs as: a local user, none of the fixed three.
fn daemon() -> Sid {
    sid_from_parts(5, &[21, 1, 2, 3, 1001])
}

/// The stock shim file, as a provider creates it.
fn stock_file() -> ObjectSecurity {
    file(
        r"C:\Program Files\Goetia\goetia-shim.exe",
        administrators(),
        vec![
            allow(system(), FULL, 0),
            allow(administrators(), FULL, 0),
            allow(everyone(), READ_EXECUTE, 0),
        ],
    )
}

/// A host file in the stock folder: the file first, then the folder and its ancestors.
fn stock_host_chain() -> Vec<ObjectSecurity> {
    let mut chain = vec![stock_file()];
    chain.extend(stock_chain());
    chain
}

/// `C:\` as a stock Windows install has it.
fn stock_root() -> ObjectSecurity {
    object(
        r"C:\",
        system(),
        vec![
            allow(administrators(), FULL, OI_CI),
            allow(system(), FULL, OI_CI),
            allow(users(), READ_EXECUTE, OI_CI),
            allow(authenticated_users(), MODIFY, OI_CI_IO),
            allow(authenticated_users(), FILE_APPEND_DATA, 0),
        ],
    )
}

/// `C:\Program Files` as a stock Windows install has it.
fn stock_program_files() -> ObjectSecurity {
    object(
        r"C:\Program Files",
        trusted_installer(),
        vec![
            allow(trusted_installer(), FULL, 0),
            allow(trusted_installer(), FULL, CONTAINER_INHERIT | INHERIT_ONLY),
            allow(system(), MODIFY, 0),
            allow(system(), FULL, OI_CI_IO),
            allow(administrators(), MODIFY, 0),
            allow(administrators(), FULL, OI_CI_IO),
            allow(users(), READ_EXECUTE, 0),
            allow(users(), GENERIC_READ_EXECUTE, OI_CI_IO),
            allow(creator_owner(), FULL, OI_CI_IO),
            allow(application_packages(), READ_EXECUTE, 0),
            allow(application_packages(), GENERIC_READ_EXECUTE, OI_CI_IO),
        ],
    )
}

/// The folder a provider creates: SYSTEM and Administrators full control, Everyone read and execute.
fn protected_target() -> ObjectSecurity {
    target_folder(
        r"C:\Program Files\Goetia",
        administrators(),
        vec![
            allow(system(), FULL, OI_CI),
            allow(administrators(), FULL, OI_CI),
            allow(everyone(), READ_EXECUTE, OI_CI),
        ],
    )
}

fn stock_chain() -> Vec<ObjectSecurity> {
    vec![protected_target(), stock_program_files(), stock_root()]
}

fn refused(chain: &[ObjectSecurity]) -> Unsafe {
    verdict(chain, None).expect_err("the chain must be refused")
}

#[skuld::test]
fn the_stock_program_files_chain_is_accepted() {
    assert!(verdict(&stock_chain(), None).is_ok());
}

/// `C:\ProgramData` as a stock Windows install has it: `Users` may add files and folders to it and change its
/// attributes and extended attributes (`icacls`: `(CI)(WD,AD,WEA,WA)`). It holds the system's own folders, so the
/// right to change its attributes cannot make it a junction.
fn stock_program_data() -> ObjectSecurity {
    object(
        r"C:\ProgramData",
        system(),
        vec![
            allow(system(), FULL, OI_CI),
            allow(administrators(), FULL, OI_CI),
            allow(creator_owner(), FULL, OI_CI_IO),
            allow(users(), READ_EXECUTE, OI_CI),
            allow(
                users(),
                FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY | FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES,
                CONTAINER_INHERIT,
            ),
        ],
    )
}

/// `C:\ProgramData\Goetia` as an install makes it, as an object of `kind` (the target folder, or one further up).
fn made_goetia(kind: ObjectKind) -> ObjectSecurity {
    ObjectSecurity {
        kind,
        ..object(
            r"C:\ProgramData\Goetia",
            administrators(),
            vec![
                allow(system(), FULL, OI_CI),
                allow(administrators(), FULL, OI_CI),
                allow(everyone(), READ_EXECUTE, OI_CI),
            ],
        )
    }
}

/// What every hosted install judges: `Goetia` as it makes it, and `logs` in it, in the stock `%ProgramData%`, whose
/// rights for `Users` to add to it and change its attributes count only on the folder goetia writes into.
#[skuld::test]
fn a_protected_folder_in_the_stock_program_data_is_accepted() {
    let logs = target_folder(
        r"C:\ProgramData\Goetia\logs",
        administrators(),
        vec![allow(system(), FULL, OI_CI), allow(administrators(), FULL, OI_CI)],
    );
    let goetia = made_goetia(ObjectKind::Folder);
    assert!(verdict(&[logs, goetia, stock_program_data(), stock_root()], None).is_ok());
    let goetia = made_goetia(ObjectKind::TargetFolder);
    assert!(verdict(&[goetia, stock_program_data(), stock_root()], None).is_ok());
}

/// While it is empty, an account with any one of these rights on `Goetia` (or a provider's folder) can make it a
/// junction, and what goetia then makes in it lands where that account chose (measured: `FSCTL_SET_REPARSE_POINT`
/// through a handle with that right alone).
#[skuld::test]
fn an_empty_target_folder_refuses_each_right_that_makes_it_a_junction() {
    let cases = [
        (FILE_ADD_FILE, ADD_ENTRIES_TO),
        (FILE_ADD_SUBDIRECTORY, ADD_ENTRIES_TO),
        (FILE_WRITE_ATTRIBUTES, MAKE_A_JUNCTION_OF),
    ];
    for (mask, right) in cases {
        let mut goetia = made_goetia(ObjectKind::TargetFolder);
        goetia.dacl.as_mut().unwrap().push(allow(users(), mask, 0));

        let refusal = refused(&[goetia, stock_program_data(), stock_root()]);
        assert_eq!(
            (refusal.right, refusal.account, refusal.path),
            (right, users(), PathBuf::from(r"C:\ProgramData\Goetia")),
            "{mask:#x}"
        );
    }
}

#[skuld::test]
fn a_target_that_is_an_existing_stock_folder_is_judged_as_one() {
    assert!(verdict(&[stock_program_files(), stock_root()], None).is_ok());
}

/// A provider's folder (a caller chooses where) in which `Users` may add files is refused; the same entry on a folder
/// further up, which holds the next folder on the way, is accepted.
#[skuld::test]
fn an_account_that_may_add_files_is_refused_in_the_target_folder_and_accepted_further_up() {
    let add = allow(users(), FILE_ADD_FILE | FILE_APPEND_DATA, OI_CI);
    let mut chain = stock_chain();
    chain[1].dacl.as_mut().unwrap().push(add.clone());
    assert!(verdict(&chain, None).is_ok());

    chain[0].dacl.as_mut().unwrap().push(add);
    let refusal = refused(&chain);
    assert_eq!(
        (refusal.right, refusal.account, refusal.path),
        (ADD_ENTRIES_TO, users(), PathBuf::from(r"C:\Program Files\Goetia"))
    );
}

/// Generic write maps to rights that change neither permissions, owner nor the entries, so a folder further up
/// accepts it; it holds the rights to add an entry and to change attributes, which the target folder refuses.
#[skuld::test]
fn generic_write_is_accepted_further_up_and_refused_in_the_target_folder() {
    let write = allow(users(), GENERIC_WRITE, OI_CI);
    let mut chain = stock_chain();
    chain[1].dacl.as_mut().unwrap().push(write.clone());
    assert!(verdict(&chain, None).is_ok());

    chain[0].dacl.as_mut().unwrap().push(write);
    assert_eq!(refused(&chain).path, PathBuf::from(r"C:\Program Files\Goetia"));
}

/// The folder that holds the host is where its DLLs are looked for first: an account that may add a file there
/// chooses code the host loads.
#[skuld::test]
fn the_folder_that_holds_the_host_refuses_an_account_that_may_add_files() {
    let mut chain = stock_host_chain();
    chain[1].dacl.as_mut().unwrap().push(allow(users(), FILE_ADD_FILE, 0));
    let refusal = refused(&chain);
    assert_eq!(
        (refusal.right, refusal.path),
        (ADD_ENTRIES_TO, PathBuf::from(r"C:\Program Files\Goetia"))
    );
}

#[skuld::test]
fn the_stock_host_file_and_its_folders_are_accepted() {
    assert!(verdict(&stock_host_chain(), None).is_ok());
}

#[skuld::test]
fn each_right_that_changes_a_file_is_refused_with_its_own_wording() {
    let cases = [
        (FILE_WRITE_DATA, WRITE_TO),
        (FILE_APPEND_DATA, WRITE_TO),
        (GENERIC_WRITE, WRITE_TO),
        (MODIFY, WRITE_TO),
        (WRITE_DAC, CHANGE_PERMISSIONS_OF),
        (WRITE_OWNER, TAKE_OWNERSHIP_OF),
        (DELETE, DELETE_OR_RENAME),
    ];
    for (mask, right) in cases {
        let mut chain = stock_host_chain();
        chain[0].dacl.as_mut().unwrap().push(allow(users(), mask, 0));
        let refusal = refused(&chain);
        assert_eq!(refusal.right, right, "mask {mask:#x}");
        assert_eq!(refusal.path, PathBuf::from(r"C:\Program Files\Goetia\goetia-shim.exe"));
        assert_eq!(refusal.account, users(), "mask {mask:#x}");
    }
}

/// Extended attributes are not what a process is made of, and do not change the file's contents or who may change
/// them.
#[skuld::test]
fn a_host_file_whose_extended_attributes_alone_can_be_written_is_accepted() {
    let mut chain = stock_host_chain();
    chain[0].dacl.as_mut().unwrap().push(allow(users(), FILE_WRITE_EA, 0));
    assert!(verdict(&chain, None).is_ok());
}

/// The right to change a host file's attributes lets its holder set a reparse point on it, making it a link to
/// another program; no stock install grants it.
#[skuld::test]
fn a_host_file_refuses_the_right_to_change_its_attributes() {
    let mut chain = stock_host_chain();
    chain[0]
        .dacl
        .as_mut()
        .unwrap()
        .push(allow(users(), FILE_WRITE_ATTRIBUTES, 0));
    let refusal = refused(&chain);
    assert_eq!(
        (refusal.right, refusal.account, refusal.path),
        (
            MAKE_A_LINK_OF,
            users(),
            PathBuf::from(r"C:\Program Files\Goetia\goetia-shim.exe")
        )
    );
}

#[skuld::test]
fn delete_child_means_nothing_on_a_file() {
    let mut chain = stock_host_chain();
    chain[0]
        .dacl
        .as_mut()
        .unwrap()
        .push(allow(users(), FILE_DELETE_CHILD, 0));
    assert!(verdict(&chain, None).is_ok());
}

#[skuld::test]
fn an_inherit_only_ace_on_a_file_grants_nothing() {
    let mut chain = stock_host_chain();
    chain[0].dacl.as_mut().unwrap().push(allow(users(), FULL, OI_CI_IO));
    assert!(verdict(&chain, None).is_ok());
}

#[skuld::test]
fn a_file_an_untrusted_account_owns_is_refused_as_owned() {
    let mut chain = stock_host_chain();
    chain[0].owner = users();
    let refusal = refused(&chain);
    assert_eq!(refusal.right, OWN);
    assert_eq!(refusal.path, PathBuf::from(r"C:\Program Files\Goetia\goetia-shim.exe"));
}

#[skuld::test]
fn a_file_with_a_null_dacl_is_refused() {
    let mut chain = stock_host_chain();
    chain[0].dacl = None;
    assert_eq!(refused(&chain).right, DO_ANYTHING_TO);
}

/// A file inherits what a doctored folder grants, so both are unsafe for one cause: the folder is
/// the one to fix, and is what is named.
#[skuld::test]
fn an_unsafe_folder_is_reported_before_the_host_file_in_it() {
    let mut chain = stock_host_chain();
    chain[0].dacl.as_mut().unwrap().push(allow(users(), FILE_WRITE_DATA, 0));
    chain[1].dacl.as_mut().unwrap().push(allow(users(), WRITE_DAC, 0));
    let refusal = refused(&chain);
    assert_eq!(refusal.path, PathBuf::from(r"C:\Program Files\Goetia"));
    assert_eq!(refusal.right, CHANGE_PERMISSIONS_OF);
}

#[skuld::test]
fn a_host_file_is_reported_when_every_folder_is_safe() {
    let mut chain = stock_host_chain();
    chain[0].dacl.as_mut().unwrap().push(allow(users(), FILE_WRITE_DATA, 0));
    assert_eq!(
        refused(&chain).path,
        PathBuf::from(r"C:\Program Files\Goetia\goetia-shim.exe")
    );
}

/// A link to a file is judged as a file, and so is the file it leads to; the folders on the way are
/// judged as folders. `FolderCheck::check` reads this chain of a host link that a provider checks itself; an install
/// refuses the link before it checks the host (`refuse_host_link`).
#[skuld::test]
fn a_file_the_chain_reaches_through_a_link_is_judged_as_a_file() {
    let link = file(r"C:\Goetia\host.exe", administrators(), vec![allow(system(), FULL, 0)]);
    let mut target = stock_file();
    target.dacl.as_mut().unwrap().push(allow(users(), FILE_WRITE_DATA, 0));
    let mut chain = vec![link, target];
    chain.extend(stock_chain());
    let refusal = refused(&chain);
    assert_eq!(refusal.right, WRITE_TO);
    assert_eq!(refusal.path, PathBuf::from(r"C:\Program Files\Goetia\goetia-shim.exe"));
}

#[skuld::test]
fn an_inherit_only_ace_grants_nothing_to_the_object_it_is_on() {
    let mut chain = stock_chain();
    chain[0].dacl.as_mut().unwrap().push(allow(users(), FULL, OI_CI_IO));
    assert!(verdict(&chain, None).is_ok());
}

#[skuld::test]
fn trusted_accounts_may_do_anything() {
    let chain = vec![object(
        r"C:\X",
        system(),
        vec![
            allow(system(), FULL, 0),
            allow(administrators(), FULL, 0),
            allow(trusted_installer(), FULL, 0),
        ],
    )];
    assert!(verdict(&chain, None).is_ok());
}

#[skuld::test]
fn each_dangerous_right_is_refused_with_its_own_wording() {
    let cases = [
        (WRITE_DAC, CHANGE_PERMISSIONS_OF),
        (WRITE_OWNER, TAKE_OWNERSHIP_OF),
        (DELETE, DELETE_OR_RENAME),
        (FILE_DELETE_CHILD, DELETE_OR_RENAME_ENTRIES_IN),
    ];
    for (mask, right) in cases {
        let mut chain = stock_chain();
        chain[0].dacl.as_mut().unwrap().push(allow(users(), mask, 0));
        let refusal = refused(&chain);
        assert_eq!(refusal.right, right, "mask {mask:#x}");
        assert_eq!(refusal.path, PathBuf::from(r"C:\Program Files\Goetia"));
        assert_eq!(refusal.account, users(), "mask {mask:#x}");
    }
}

#[skuld::test]
fn an_untrusted_owner_is_refused_as_owning() {
    let mut chain = stock_chain();
    chain[0].owner = users();
    let refusal = refused(&chain);
    assert_eq!(refusal.right, OWN);
    assert_eq!(refusal.account, users());
    assert_eq!(refusal.path, PathBuf::from(r"C:\Program Files\Goetia"));
}

#[skuld::test]
fn generic_all_is_mapped_before_it_is_judged() {
    let mut chain = stock_chain();
    chain[0]
        .dacl
        .as_mut()
        .unwrap()
        .push(allow(everyone(), GENERIC_ALL, OI_CI));
    let refusal = refused(&chain);
    assert_eq!(refusal.right, CHANGE_PERMISSIONS_OF);
    assert_eq!(refusal.account, everyone());
}

#[skuld::test]
fn delete_child_on_the_parent_names_the_parent() {
    let mut chain = stock_chain();
    chain[1]
        .dacl
        .as_mut()
        .unwrap()
        .push(allow(users(), FILE_DELETE_CHILD, 0));
    let refusal = refused(&chain);
    assert_eq!(refusal.right, DELETE_OR_RENAME_ENTRIES_IN);
    assert_eq!(refusal.path, PathBuf::from(r"C:\Program Files"));
}

#[skuld::test]
fn delete_child_on_the_target_names_the_target() {
    let mut chain = stock_chain();
    chain[0]
        .dacl
        .as_mut()
        .unwrap()
        .push(allow(users(), FILE_DELETE_CHILD, 0));
    let refusal = refused(&chain);
    assert_eq!(refusal.right, DELETE_OR_RENAME_ENTRIES_IN);
    assert_eq!(refusal.path, PathBuf::from(r"C:\Program Files\Goetia"));
}

#[skuld::test]
fn a_null_dacl_on_an_ancestor_is_refused_naming_the_ancestor() {
    let mut chain = stock_chain();
    chain[1].dacl = None;
    let refusal = refused(&chain);
    assert_eq!(refusal.right, DO_ANYTHING_TO);
    assert_eq!(refusal.path, PathBuf::from(r"C:\Program Files"));
    assert_eq!(refusal.account, everyone());
}

#[skuld::test]
fn a_deny_ace_does_not_cancel_an_allow_ace() {
    let mut chain = stock_chain();
    let dacl = chain[0].dacl.as_mut().unwrap();
    dacl.insert(0, deny(users(), WRITE_DAC, 0));
    dacl.push(allow(users(), WRITE_DAC, 0));
    assert_eq!(refused(&chain).right, CHANGE_PERMISSIONS_OF);
}

/// A callback entry's condition is not read, so it is judged as if it always applies: an allow
/// refuses exactly as the plain entry would, and a deny credits nothing, as a plain one does not.
#[skuld::test]
fn a_conditional_entry_is_judged_as_a_plain_one() {
    let conditional = |allow: bool| Ace {
        allow,
        conditional: true,
        ..allow_entry()
    };
    let with = |ace: Ace| {
        let mut chain = stock_host_chain();
        chain[0].dacl.as_mut().unwrap().push(ace);
        chain
    };

    let plain = refused(&with(allow_entry()));
    assert_eq!(refused(&with(conditional(true))), plain);
    assert_eq!(plain.right, CHANGE_PERMISSIONS_OF);
    assert_eq!(plain.account, users());
    assert!(verdict(&with(conditional(false)), None).is_ok());
}

/// An untrusted account's entry granting `WRITE_DAC`.
fn allow_entry() -> Ace {
    allow(users(), WRITE_DAC, 0)
}

/// The library's masks and refusal phrases as literals, which the other tests take from the
/// library's own constants: a wrong value there changes code and expectation together, but not
/// this. Masks are as `winnt.h` and `icacls` give them.
#[skuld::test]
fn the_masks_and_phrases_are_these_literals() {
    assert_eq!(FILE_ALL_ACCESS, 0x1F_01FF);
    assert_eq!(FILE_GENERIC_READ | FILE_GENERIC_EXECUTE, 0x12_00A9);
    assert_eq!(WRITE_DAC, 0x4_0000);
    assert_eq!(WRITE_OWNER, 0x8_0000);
    assert_eq!(DELETE, 0x1_0000);
    assert_eq!(FILE_WRITE_DATA, 0x2);
    assert_eq!(FILE_APPEND_DATA, 0x4);
    assert_eq!(FILE_DELETE_CHILD, 0x40);
    assert_eq!(FILE_WRITE_ATTRIBUTES, 0x100);
    assert_eq!(INHERIT_ONLY_ACE, 0x08);

    assert_eq!(OWN, "own");
    assert_eq!(DO_ANYTHING_TO, "do anything to");
    assert_eq!(BYPASS_ACCESS_CONTROL_ON, "bypass access control on");
    assert_eq!(CHANGE_PERMISSIONS_OF, "change permissions of");
    assert_eq!(TAKE_OWNERSHIP_OF, "take ownership of");
    assert_eq!(DELETE_OR_RENAME, "delete or rename");
    assert_eq!(DELETE_OR_RENAME_ENTRIES_IN, "delete or rename entries in");
    assert_eq!(WRITE_TO, "write to");
    assert_eq!(ADD_ENTRIES_TO, "add entries to");
    assert_eq!(MAKE_A_JUNCTION_OF, "make a junction of");
    assert_eq!(MAKE_A_LINK_OF, "make a link of");
    assert_eq!(FILE_ADD_FILE, 0x2);
    assert_eq!(FILE_ADD_SUBDIRECTORY, 0x4);
}

#[skuld::test]
fn a_deny_ace_alone_refuses_nothing() {
    let mut chain = stock_chain();
    chain[0].dacl.as_mut().unwrap().insert(0, deny(users(), FULL, 0));
    assert!(verdict(&chain, None).is_ok());
}

#[skuld::test]
fn the_nearest_object_to_the_target_is_reported_first() {
    let mut chain = stock_chain();
    chain[2].owner = users();
    chain[1].owner = users();
    assert_eq!(refused(&chain).path, PathBuf::from(r"C:\Program Files"));
}

// The daemon's account and the folder a daemon's own log is made in ---------------------------------------------------

/// `C:\Logs\app` as an administrator makes it for a daemon: nobody but SYSTEM and Administrators holds
/// anything, and what is made in it inherits that.
fn stock_log_folder() -> ObjectSecurity {
    target_folder(
        r"C:\Logs\app",
        administrators(),
        vec![allow(system(), FULL, OI_CI), allow(administrators(), FULL, OI_CI)],
    )
}

/// The log's own folder first, then the folders above it.
fn log_chain() -> Vec<ObjectSecurity> {
    vec![stock_log_folder(), stock_root()]
}

#[skuld::test]
fn the_daemons_account_is_trusted_beside_the_fixed_three() {
    let mut chain = stock_chain();
    chain[0].owner = daemon();
    chain[0].dacl.as_mut().unwrap().push(allow(daemon(), FULL, OI_CI));

    assert!(verdict(&chain, Some(&daemon())).is_ok());
    let refusal = refused_by(&chain, None);
    assert_eq!((refusal.right, refusal.account), (OWN, daemon()));
}

#[skuld::test]
fn only_the_daemons_own_account_is_credited_and_no_one_in_its_group() {
    let mut chain = stock_chain();
    chain[0].dacl.as_mut().unwrap().push(allow(users(), WRITE_DAC, 0));

    let refusal = refused_by(&chain, Some(&daemon()));

    assert_eq!(refusal.account, users());
    assert_eq!(refusal.right, CHANGE_PERMISSIONS_OF);
}

#[skuld::test]
fn a_log_folder_refuses_each_right_that_adds_an_entry_to_an_untrusted_account() {
    let cases = [
        FILE_ADD_FILE,
        FILE_ADD_SUBDIRECTORY,
        FILE_ADD_FILE | FILE_APPEND_DATA,
        GENERIC_WRITE,
    ];
    for mask in cases {
        let mut chain = log_chain();
        chain[0].dacl.as_mut().unwrap().push(allow(users(), mask, OI_CI));
        let refusal = refused_by(&chain, Some(&daemon()));
        assert_eq!(refusal.right, ADD_ENTRIES_TO, "mask {mask:#x}");
        assert_eq!(refusal.account, users(), "mask {mask:#x}");
        assert_eq!(refusal.path, PathBuf::from(r"C:\Logs\app"), "mask {mask:#x}");
    }
}

/// Where an account may add files, a folder is fine for an ordinary one and not for the log's own.
#[skuld::test]
fn the_same_entry_is_refused_in_the_logs_folder_and_accepted_in_a_folder_above_it() {
    let add = allow(users(), FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY, OI_CI);
    let mut chain = log_chain();
    chain[1].dacl.as_mut().unwrap().push(add.clone());
    assert!(verdict(&chain, Some(&daemon())).is_ok());

    chain[0].dacl.as_mut().unwrap().push(add);
    assert_eq!(refused_by(&chain, Some(&daemon())).right, ADD_ENTRIES_TO);
}

#[skuld::test]
fn a_log_folder_lets_the_daemon_and_the_fixed_three_add_entries() {
    let mut chain = log_chain();
    let dacl = chain[0].dacl.as_mut().unwrap();
    for account in [daemon(), system(), administrators(), trusted_installer()] {
        dacl.push(allow(account, MODIFY, OI_CI));
    }
    assert!(verdict(&chain, Some(&daemon())).is_ok());
    assert_eq!(refused_by(&chain, None).account, daemon());
}

#[skuld::test]
fn a_log_folder_is_still_refused_for_every_right_any_folder_is() {
    let cases = [
        (WRITE_DAC, CHANGE_PERMISSIONS_OF),
        (WRITE_OWNER, TAKE_OWNERSHIP_OF),
        (DELETE, DELETE_OR_RENAME),
        (FILE_DELETE_CHILD, DELETE_OR_RENAME_ENTRIES_IN),
        // The right to add entries is reported last.
        (FILE_ADD_FILE | WRITE_DAC, CHANGE_PERMISSIONS_OF),
    ];
    for (mask, right) in cases {
        let mut chain = log_chain();
        chain[0].dacl.as_mut().unwrap().push(allow(users(), mask, 0));
        assert_eq!(refused_by(&chain, Some(&daemon())).right, right, "mask {mask:#x}");
    }
    let mut chain = log_chain();
    chain[0].owner = users();
    assert_eq!(refused_by(&chain, Some(&daemon())).right, OWN);
    let mut chain = log_chain();
    chain[0].dacl = None;
    assert_eq!(refused_by(&chain, Some(&daemon())).right, DO_ANYTHING_TO);
}

/// An inherit-only entry grants nothing to the folder it is on, whatever it will grant what is made in it: that is
/// judged on the file the shim will make, not here.
#[skuld::test]
fn an_inherit_only_entry_adds_nothing_to_the_log_folder_itself() {
    let mut chain = log_chain();
    chain[0].dacl.as_mut().unwrap().push(allow(users(), MODIFY, OI_CI_IO));
    assert!(verdict(&chain, Some(&daemon())).is_ok());
}

/// A log's folder is judged before the file the log is, as any folder is, and a folder of any kind before a file.
#[skuld::test]
fn a_log_folder_is_judged_with_the_folders_before_the_file() {
    let mut chain = vec![
        file(
            r"C:\Logs\app\app.log",
            administrators(),
            vec![allow(users(), FILE_WRITE_DATA, 0)],
        ),
        stock_log_folder(),
    ];
    chain[1].dacl.as_mut().unwrap().push(allow(users(), FILE_ADD_FILE, 0));
    assert_eq!(refused_by(&chain, Some(&daemon())).path, PathBuf::from(r"C:\Logs\app"));
}

/// The right to change a folder's attributes is enough to make the folder goetia writes into (here a log's) a junction
/// while it is empty (measured: `FSCTL_SET_REPARSE_POINT` through a handle with only that right); its extended
/// attributes are not. A folder further up holds the next folder on the way, and a folder that holds an entry cannot
/// be made one.
#[skuld::test]
fn a_target_folder_refuses_the_right_to_change_its_attributes_and_no_folder_further_up_does() {
    let mut chain = log_chain();
    chain[0]
        .dacl
        .as_mut()
        .unwrap()
        .push(allow(users(), FILE_WRITE_EA, OI_CI));
    chain[1]
        .dacl
        .as_mut()
        .unwrap()
        .push(allow(users(), FILE_WRITE_ATTRIBUTES, OI_CI));
    assert!(verdict(&chain, Some(&daemon())).is_ok());

    chain[0]
        .dacl
        .as_mut()
        .unwrap()
        .push(allow(users(), FILE_WRITE_ATTRIBUTES, 0));
    let refusal = refused_by(&chain, Some(&daemon()));
    assert_eq!(
        (refusal.right, refusal.account, refusal.path),
        (MAKE_A_JUNCTION_OF, users(), PathBuf::from(r"C:\Logs\app"))
    );
}

/// `OWNER RIGHTS` stands for the owner of the object its entry is on, whoever that is: trusted where the owner is.
#[skuld::test]
fn an_owner_rights_entry_is_trusted_where_the_objects_owner_is() {
    let mut chain = stock_chain();
    chain[0].dacl.as_mut().unwrap().push(allow(owner_rights(), FULL, OI_CI));
    assert!(verdict(&chain, None).is_ok(), "a shim folder that administrators own");

    let mut chain = log_chain();
    chain.insert(
        0,
        file(r"C:\Logs\app\app.log", daemon(), vec![allow(owner_rights(), MODIFY, 0)]),
    );
    assert!(verdict(&chain, Some(&daemon())).is_ok(), "a log the daemon owns");

    chain[0].owner = users();
    let refusal = refused_by(&chain, Some(&daemon()));
    assert_eq!((refusal.right, refusal.account), (OWN, users()));
}

/// `C:\Goetia`, a junction an administrator made, granting `Users` `mask` on itself.
fn link_granting_users(mask: u32) -> ObjectSecurity {
    ObjectSecurity {
        kind: ObjectKind::Link,
        ..object(
            r"C:\Goetia",
            administrators(),
            vec![allow(system(), FULL, 0), allow(users(), mask, 0)],
        )
    }
}

/// A link on the way to a daemon's log is refused for each right that retargets it.
#[skuld::test]
fn a_link_on_the_way_to_a_daemons_log_refuses_the_rights_that_retarget_it() {
    for mask in [FILE_WRITE_ATTRIBUTES, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY] {
        let mut chain = log_chain();
        chain.insert(1, link_granting_users(mask));

        let refusal = refused_by(&chain, Some(&daemon()));
        assert_eq!(
            (refusal.right, refusal.account, refusal.path),
            (RETARGET, users(), PathBuf::from(r"C:\Goetia")),
            "{mask:#x}"
        );
    }
}

/// A link on the way to the shim's own folders is refused for each right that retargets it, as on the way to a
/// daemon's log: whoever holds one chooses where the folder is.
#[skuld::test]
fn a_link_on_the_way_to_the_shims_own_folders_refuses_the_rights_that_retarget_it() {
    for mask in [FILE_WRITE_ATTRIBUTES, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY] {
        let chain = [protected_target(), link_granting_users(mask), stock_root()];

        let refusal = refused(&chain);
        assert_eq!(
            (refusal.right, refusal.account, refusal.path),
            (RETARGET, users(), PathBuf::from(r"C:\Goetia")),
            "{mask:#x}"
        );
    }
}

/// A link only trusted accounts can change passes on the way to the shim's own folders.
#[skuld::test]
fn a_link_nobody_else_can_retarget_is_accepted_on_the_way_to_the_shims_own_folders() {
    let chain = [protected_target(), link_granting_users(READ_EXECUTE), stock_root()];
    assert!(verdict(&chain, None).is_ok());
}

fn refused_by(chain: &[ObjectSecurity], daemon: Option<&Sid>) -> Unsafe {
    verdict(chain, daemon).expect_err("the chain must be refused")
}

#[cfg(windows)]
pub(in crate::backend::scm) mod windows {
    use super::system::{
        ObjectId, copy_sid, display_path, identity_of, is_unreadable, kernel_object_dacl, kernel_object_owner, parse,
        read_chain, refuse_unknown, resolve_target,
    };
    use super::*;
    use crate::error::Error;
    use std::io;

    fn disabled() -> FolderCheck {
        FolderCheck::new(CheckPermissions::Disable)
    }
    fn enabled() -> FolderCheck {
        FolderCheck::new(CheckPermissions::Enable)
    }

    /// Everyone has full control, inherited; no owner is named, so an unelevated token can make a folder with it.
    pub(in crate::backend::scm) fn open_to_everyone() -> Descriptor {
        Descriptor::from_sddl("D:P(A;OICI;FA;;;WD)").unwrap()
    }

    /// A new folder in `parent`, made with [`open_to_everyone`]. Returns its final path.
    fn world_writable_folder(parent: &Path) -> PathBuf {
        let folder = parent.join("open");
        open_to_everyone()
            .create_each(std::slice::from_ref(&folder), &Judged::Unjudged)
            .unwrap();
        folder.canonicalize().unwrap()
    }

    /// An unnamed mutex of this process, with a protected DACL of one entry for Everyone, which
    /// `kernel_object_owner` and `kernel_object_dacl` read back, each its own part.
    #[skuld::test]
    fn a_kernel_objects_owner_and_dacl_are_read_back() {
        use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
        use windows_sys::Win32::System::Threading::CreateMutexW;

        let descriptor = Descriptor::from_sddl("D:P(A;;GA;;;WD)").unwrap();
        let attributes = descriptor.attributes();
        // SAFETY: `attributes` points at `descriptor`, live for the call; the mutex has no name.
        let raw = unsafe { CreateMutexW(&attributes, 0, std::ptr::null()) };
        assert!(!raw.is_null(), "{}", io::Error::last_os_error());
        // SAFETY: a valid handle `CreateMutexW` just returned and nothing else owns.
        let mutex = unsafe { OwnedHandle::from_raw_handle(raw) };
        let name = Path::new("a test mutex");

        let owner = kernel_object_owner(mutex.as_raw_handle(), name).unwrap();
        let dacl = kernel_object_dacl(mutex.as_raw_handle(), name).unwrap();

        assert!(crate::backend::scm::sid::is_whole_sid(&owner));
        assert!(dacl.protected);
        let aces = dacl.aces.expect("the DACL was set");
        assert_eq!(aces.len(), 1);
        assert_eq!(aces[0].trustee, everyone());
        assert!(aces[0].allow);
        assert!(!aces[0].conditional);
    }

    /// A volume that keeps no ACLs is refused: no owner or permissions can be read back from it.
    /// The named-pipe file system is one that does not keep them.
    #[skuld::test]
    fn a_volume_that_keeps_no_acls_is_refused() {
        let refusal = require_acls_under(Path::new(r"\\.\pipe\")).expect_err("the pipe file system keeps no ACLs");

        assert!(
            matches!(
                refusal,
                Error::FolderUnsafe {
                    right: BYPASS_ACCESS_CONTROL_ON,
                    ..
                }
            ),
            "{refusal:?}"
        );
    }

    #[skuld::test]
    fn a_disabled_check_reads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(disabled().check(&dir.path().join("missing").join("deeper")).is_ok());
        assert!(disabled().check(Path::new(r"Z:\no\such\volume")).is_ok());
    }

    #[skuld::test]
    fn a_disabled_file_check_reads_nothing() {
        assert!(disabled().check(Path::new(r"Z:\no\such\volume\host.exe")).is_ok());
    }

    #[skuld::test]
    fn the_chain_of_a_file_starts_with_the_file_and_only_it_is_not_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().canonicalize().unwrap().join("host.exe");
        std::fs::write(&exe, b"x").unwrap();
        let chain = read_chain(&exe).unwrap().0;
        assert_eq!(chain[0].path, display_path(&exe));
        assert_eq!(chain[0].kind, ObjectKind::File);
        assert_eq!(
            (&chain[1].path, chain[1].kind),
            (&display_path(exe.parent().unwrap()), ObjectKind::TargetFolder),
            "the file's folder is the one goetia writes into"
        );
        assert!(
            chain[2..].iter().all(|object| object.kind == ObjectKind::Folder),
            "{chain:?}"
        );
    }

    /// The folder is judged before the file in it, so a file's check refuses for the folder.
    #[skuld::test]
    fn a_host_file_in_a_folder_everyone_can_write_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let folder = world_writable_folder(dir.path());
        let exe = folder.join("host.exe");
        std::fs::write(&exe, b"x").unwrap();

        let Err(Error::FolderUnsafe { path, .. }) = enabled().check(&exe) else {
            panic!("a file in a folder everyone can write must be refused");
        };
        assert_eq!(path, display_path(&folder));
    }

    #[skuld::test]
    fn the_chain_of_a_directory_runs_from_it_to_the_volume_root() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().canonicalize().unwrap();
        let chain = read_chain(&target).unwrap().0;
        let paths: Vec<&Path> = chain.iter().map(|o| o.path.as_path()).collect();
        let want: Vec<PathBuf> = target.ancestors().map(display_path).collect();
        assert_eq!(paths, want.iter().map(PathBuf::as_path).collect::<Vec<_>>());
        assert_eq!(chain[0].kind, ObjectKind::TargetFolder);
        assert!(chain[1..].iter().all(|object| object.kind == ObjectKind::Folder));
        for object in &chain {
            assert!(!object.owner.is_empty(), "{}", object.path.display());
            crate::testing::shown_sid(&object.owner);
        }
    }

    #[skuld::test]
    fn a_missing_target_is_represented_by_its_first_existing_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().canonicalize().unwrap();
        let (chain, judged) = read_chain(&existing.join("a").join("b")).unwrap();
        assert_eq!(chain[0].path, display_path(&existing));
        assert_eq!(judged, existing, "judged where the folder is made");
        // The ancestor is not the folder goetia writes into: goetia makes that in it, so it then holds it.
        assert!(
            chain.iter().all(|object| object.kind == ObjectKind::Folder),
            "{chain:?}"
        );
    }

    /// A target that is a link is judged as a link, and the folder goetia writes into is the one it leads to.
    #[skuld::test]
    fn the_target_folder_of_a_link_is_where_it_leads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.join("link");
        junction(&link, &real);

        let (chain, judged) = read_chain(&link).unwrap();
        assert_eq!(judged, real.canonicalize().unwrap(), "judged where the link leads");
        let kinds: Vec<(&Path, ObjectKind)> = chain.iter().map(|o| (o.path.as_path(), o.kind)).collect();
        assert_eq!(
            kinds[..2],
            [
                (display_path(&link).as_path(), ObjectKind::Link),
                (display_path(&real).as_path(), ObjectKind::TargetFolder)
            ],
            "{kinds:?}"
        );
        assert!(
            kinds[2..].iter().all(|(_, kind)| *kind == ObjectKind::Folder),
            "{kinds:?}"
        );
    }

    /// A junction (no privilege needed, unlike a symlink) at `link` to the existing `target`.
    pub(in crate::backend::scm) fn junction(link: &Path, target: &Path) {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stdout));
    }

    /// A host reached through a junction to its folder: the host is the file, the junction a link, the folder it
    /// leads to the one folder goetia writes into, and every other object a folder.
    #[skuld::test]
    fn the_chain_of_a_host_in_a_junctioned_folder_reads_the_junction_as_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("host.exe"), b"MZ").unwrap();
        let through = root.join("through");
        junction(&through, &real);

        let chain = read_chain(&through.join("host.exe")).unwrap().0;

        let kinds: Vec<(&Path, ObjectKind)> = chain.iter().map(|o| (o.path.as_path(), o.kind)).collect();
        assert_eq!(kinds[0].1, ObjectKind::File, "{kinds:?}");
        for (path, kind) in &kinds[1..] {
            let wanted = if *path == display_path(&through) {
                ObjectKind::Link
            } else if *path == display_path(&real) {
                ObjectKind::TargetFolder
            } else {
                ObjectKind::Folder
            };
            assert_eq!(*kind, wanted, "{}: {kinds:?}", path.display());
        }
        for held in [&through, &real] {
            assert!(
                kinds.iter().any(|(path, _)| *path == display_path(held)),
                "{} missing from {kinds:?}",
                held.display()
            );
        }
    }

    /// A directory symlink at `link`, which takes Developer Mode or an elevated token.
    fn symlink(target: &Path, link: &Path) {
        std::os::windows::fs::symlink_dir(target, link)
            .expect("creating a symlink needs Windows Developer Mode or an elevated token");
    }

    fn labels(chain: &[ObjectSecurity]) -> Vec<PathBuf> {
        chain.iter().map(|o| o.path.clone()).collect()
    }

    #[skuld::test]
    fn the_chain_holds_the_links_and_the_final_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.join("link");
        junction(&link, &real);

        let paths = labels(&read_chain(&link).unwrap().0);
        assert!(paths.contains(&display_path(&link)), "{paths:?}");
        assert!(paths.contains(&display_path(&real)), "{paths:?}");
        let mut unique = paths.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), paths.len(), "no object twice: {paths:?}");
    }

    #[skuld::test]
    fn a_link_reached_through_another_is_judged_with_its_parent() {
        // `outer` -> `inner\middle` -> `real`: whoever can retarget `middle` redirects the folder,
        // though neither the given path nor the final path names it.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let real = root.join("real");
        let inner = root.join("inner");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&inner).unwrap();
        let middle = inner.join("middle");
        junction(&middle, &real);
        let outer = root.join("outer");
        junction(&outer, &middle);

        let paths = labels(&read_chain(&outer).unwrap().0);
        for held in [&outer, &middle, &inner, &real, &root] {
            assert!(
                paths.contains(&display_path(held)),
                "{} missing from {paths:?}",
                held.display()
            );
        }
    }

    #[skuld::test]
    fn a_loop_of_links_ends() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (a, b) = (root.join("a"), root.join("b"));
        // `b` -> `a`, then `a` is replaced by a junction to `b`: a -> b -> a.
        std::fs::create_dir(&a).unwrap();
        junction(&b, &a);
        std::fs::remove_dir(&a).unwrap();
        junction(&a, &b);

        // A loop has no final path, so the read fails; what matters is that the walk ended.
        let outcome = read_chain(&a);
        assert!(outcome.is_err(), "{:?}", outcome.map(|(chain, _)| labels(&chain)));
    }

    #[skuld::test]
    fn a_final_path_is_opened_as_it_is_not_as_win32_would_rewrite_it() {
        // `x.` exists only through a verbatim path; opened as `x` it is another object or none.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let odd = root.join("x.");
        std::fs::create_dir(&odd).unwrap();
        // `mklink /J` stores a normalised target (`x`), so this needs a symlink.
        let link = root.join("link");
        symlink(&odd, &link);

        let paths = labels(&read_chain(&link).unwrap().0);
        assert!(paths.contains(&display_path(&odd)), "{paths:?}");
    }

    #[skuld::test]
    fn a_relative_link_target_is_resolved_where_the_system_resolves_it() {
        // `outer\sublink\link` -> `..\foo`. `sublink` leads to `elsewhere`, so the system resolves
        // the `..` there, to `root\foo`; spelled out it would be `outer\foo`, which is not there.
        // `foo` is itself a link, to `final`.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (outer, elsewhere, last) = (root.join("outer"), root.join("elsewhere"), root.join("final"));
        for made in [&outer, &elsewhere, &last] {
            std::fs::create_dir(made).unwrap();
        }
        let foo = root.join("foo");
        let sublink = outer.join("sublink");
        let link = elsewhere.join("link");
        symlink(&last, &foo);
        symlink(&elsewhere, &sublink);
        symlink(Path::new(r"..\foo"), &link);

        // An object is labelled by the first spelling it was reached by.
        let given = sublink.join("link");
        let paths = labels(&read_chain(&given).unwrap().0);
        for held in [&given, &sublink, &foo, &last] {
            assert!(
                paths.contains(&display_path(held)),
                "{} missing from {paths:?}",
                held.display()
            );
        }
    }

    #[skuld::test]
    fn a_drive_relative_link_target_is_refused() {
        // `CreateSymbolicLink` resolves `C:foo` itself and stores an absolute target, so no link
        // made through the API holds one; the target is read as the system would hand it over.
        let link = PathBuf::from(r"C:\d\link");
        let outcome = resolve_target(&link, PathBuf::from("C:foo"), || panic!("not needed"));
        let Err(Error::Os { what, path, .. }) = outcome else {
            panic!("a drive-relative target must be refused: {outcome:?}");
        };
        assert_eq!(what, "follow the link");
        assert_eq!(path, Some(link));
    }

    #[skuld::test]
    fn link_targets_are_resolved_lexically() {
        let link = PathBuf::from(r"C:\d\link");
        let parent = || Ok(PathBuf::from(r"C:\real\parent"));
        let resolve = |target: &str| resolve_target(&link, PathBuf::from(target), parent).unwrap();
        assert_eq!(resolve(r"..\foo"), PathBuf::from(r"C:\real\foo"));
        assert_eq!(resolve(r"sub\.\foo"), PathBuf::from(r"C:\real\parent\sub\foo"));
        assert_eq!(resolve(r"\foo"), PathBuf::from(r"C:\foo"));
        assert_eq!(resolve(r"D:\a\..\b"), PathBuf::from(r"D:\b"));
        // The system does not interpret `..` in a verbatim path.
        assert_eq!(resolve(r"\\?\D:\a\..\b"), PathBuf::from(r"\\?\D:\a\..\b"));
    }

    #[skuld::test]
    fn the_file_index_stands_in_when_the_file_id_is_unsupported() {
        let unsupported = || Err(io::Error::from_raw_os_error(87));
        let index = || Ok(ObjectId::Index { volume: 7, index: 1 });
        let id = ObjectId::Id { volume: 1, id: [2; 16] };
        assert_eq!(identity_of(Ok(id), || panic!("not needed")).unwrap(), id);
        assert_eq!(
            identity_of(unsupported(), index).unwrap(),
            ObjectId::Index { volume: 7, index: 1 }
        );
        assert!(identity_of(unsupported(), unsupported).is_err());
    }

    /// A file index and a file ID that spell the same bytes are two identities: an object that the
    /// walk knows by one form is not taken for another object known by the other.
    #[skuld::test]
    fn an_identity_by_file_index_never_equals_one_by_file_id() {
        let mut id = [0; 16];
        id[..8].copy_from_slice(&5u64.to_le_bytes());
        assert_ne!(ObjectId::Index { volume: 3, index: 5 }, ObjectId::Id { volume: 3, id });
    }

    #[skuld::test]
    fn a_path_spelled_in_another_case_names_each_object_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let lower = PathBuf::from(display_path(&root).to_string_lossy().to_lowercase());

        let paths = labels(&read_chain(&lower).unwrap().0);
        let mut folded: Vec<String> = paths.iter().map(|p| p.to_string_lossy().to_lowercase()).collect();
        folded.sort();
        let before = folded.len();
        folded.dedup();
        assert_eq!(folded.len(), before, "an object twice: {paths:?}");
    }

    #[skuld::test]
    fn a_path_is_shown_without_its_verbatim_prefix_only_when_that_leaves_a_path() {
        let guid = Path::new(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\");
        assert_eq!(display_path(guid), guid);
        assert_eq!(display_path(Path::new(r"\\?\C:\a")), Path::new(r"C:\a"));
        assert_eq!(display_path(Path::new(r"\\?\UNC\h\s\a")), Path::new(r"\\h\s\a"));
    }

    /// Either an untrusted owner or Everyone's control of the permissions refuses; which depends on
    /// who owns the folder.
    #[skuld::test]
    fn a_folder_everyone_can_write_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = world_writable_folder(dir.path());

        let Err(Error::FolderUnsafe {
            path, account, right, ..
        }) = enabled().check(&target)
        else {
            panic!("a folder everyone can write must be refused");
        };
        assert_eq!(path, display_path(&target));
        assert!([OWN, CHANGE_PERMISSIONS_OF].contains(&right), "{right}");
        if right == CHANGE_PERMISSIONS_OF {
            assert_eq!(account, account_name(&everyone()));
        }
    }

    /// An in-memory ACL holding one full-control entry of `ace_type` for `trustee`.
    fn acl_with_entry(ace_type: u8, trustee: &Sid) -> Vec<u32> {
        use windows_sys::Win32::Security::{ACL, ACL_REVISION, AddAce, InitializeAcl};
        let mut ace = vec![0, 0];
        ace.extend_from_slice(&((8 + trustee.len()) as u16).to_le_bytes());
        ace.extend_from_slice(&FULL.to_le_bytes());
        ace.extend_from_slice(trustee);
        let mut acl = vec![0u32; 64];
        let pointer = acl.as_mut_ptr().cast::<ACL>();
        // SAFETY: `acl` is a zeroed, 4-aligned buffer of the length passed; `ace` is as long as its
        // header says.
        unsafe {
            assert_ne!(InitializeAcl(pointer, 256, ACL_REVISION), 0);
            assert_ne!(
                AddAce(pointer, ACL_REVISION, u32::MAX, ace.as_ptr().cast(), ace.len() as u32),
                0
            );
        }
        // `AddAce` refuses a type it does not know, so the type is written over an allowed entry's:
        // the first entry follows the 8-byte ACL header.
        acl[2] = (acl[2] & !0xFF) | u32::from(ace_type);
        acl
    }

    #[skuld::test]
    fn an_entry_goetia_cannot_read_is_told_from_a_read_that_failed() {
        let owner = system();
        // A compound entry (type 4), which goetia does not read.
        let mut acl = acl_with_entry(4, &owner);
        let acl = acl.as_mut_ptr().cast();

        // SAFETY: `owner` is a valid SID and `acl` a valid ACL, both live for the call.
        let unreadable = unsafe {
            parse(
                owner.as_ptr() as _,
                acl,
                Path::new("f"),
                &mut refuse_unknown(Path::new("f")),
            )
        }
        .unwrap_err();

        assert!(is_unreadable(&unreadable), "{unreadable:?}");
        assert!(!is_unreadable(&Error::os_at(
            "read the permissions of",
            "f",
            io::Error::other("an entry of type 4, which goetia cannot read")
        )));
    }

    /// Only the read that failed on the object is that object's: one that sits in a `Both` or under a
    /// wrapper, which says what else failed, is not.
    #[skuld::test]
    fn an_unreadable_read_inside_another_error_is_not_the_unreadable_read() {
        let owner = system();
        let mut acl = acl_with_entry(4, &owner);
        let acl = acl.as_mut_ptr().cast();
        // SAFETY: `owner` is a valid SID and `acl` a valid ACL, both live for the call.
        let unreadable = unsafe {
            parse(
                owner.as_ptr() as _,
                acl,
                Path::new("f"),
                &mut refuse_unknown(Path::new("f")),
            )
        }
        .unwrap_err();
        assert!(is_unreadable(&unreadable), "{unreadable:?}");

        let both = Error::Both {
            first: Box::new(unreadable),
            then: Box::new(Error::os("write", io::Error::other("failed"))),
        };

        assert!(!is_unreadable(&both), "{both:?}");
    }

    #[skuld::test]
    fn an_entry_goetia_can_read_is_read() {
        let owner = system();
        let mut acl = acl_with_entry(0, &owner);
        let acl = acl.as_mut_ptr().cast();

        // SAFETY: as above.
        let (found, dacl) = unsafe {
            parse(
                owner.as_ptr() as _,
                acl,
                Path::new("f"),
                &mut refuse_unknown(Path::new("f")),
            )
        }
        .unwrap();

        assert_eq!(found, owner);
        assert_eq!(dacl.unwrap().len(), 1);
    }

    /// A callback entry (types 9 and 10) is read as its plain kind, and told from it.
    #[skuld::test]
    fn a_conditional_entry_is_read_as_its_kind_and_marked() {
        let owner = system();
        for (ace_type, allow, conditional) in [(0, true, false), (1, false, false), (9, true, true), (10, false, true)]
        {
            let mut acl = acl_with_entry(ace_type, &owner);
            let acl = acl.as_mut_ptr().cast();

            // SAFETY: as above.
            let (_, dacl) = unsafe {
                parse(
                    owner.as_ptr() as _,
                    acl,
                    Path::new("f"),
                    &mut refuse_unknown(Path::new("f")),
                )
            }
            .unwrap();

            let ace = dacl.unwrap().remove(0);
            assert_eq!((ace.allow, ace.conditional), (allow, conditional), "type {ace_type}");
        }
    }

    /// Not a SID: revision 0xFF, which counts no sub-authorities, so nothing past the header is read.
    const NOT_A_SID: [u8; 16] = {
        let mut bytes = [0; 16];
        bytes[0] = 0xFF;
        bytes
    };

    /// What is named as unread is what the caller was reading: an owner is not "the permissions".
    #[skuld::test]
    fn a_sid_that_is_not_one_is_an_error_naming_what_was_read() {
        let junk = NOT_A_SID;

        // SAFETY: `junk` is as long as its header counts (no sub-authorities) and live for the call.
        let owner = unsafe { copy_sid(junk.as_ptr() as _, "read the owner of", Path::new("f")) }.unwrap_err();

        assert!(is_unreadable(&owner), "{owner:?}");
        assert!(owner.to_string().contains("read the owner of"), "{owner}");
    }

    #[skuld::test]
    fn an_owner_that_is_not_a_sid_is_unreadable_not_a_failed_read() {
        let junk = NOT_A_SID;

        // SAFETY: `junk` is as long as its header counts (no sub-authorities) and live for the call;
        // a null DACL is allowed.
        let unreadable = unsafe {
            parse(
                junk.as_ptr() as _,
                std::ptr::null_mut(),
                Path::new("f"),
                &mut refuse_unknown(Path::new("f")),
            )
        }
        .unwrap_err();

        assert!(is_unreadable(&unreadable), "{unreadable:?}");
    }

    #[skuld::test]
    fn a_nul_in_sddl_is_refused() {
        let cut = Descriptor::from_sddl("D:P(A;;GA;;;WD)\0junk")
            .err()
            .expect("a NUL ends nothing here");
        assert!(matches!(cut, Error::Os { .. }), "{cut:?}");
        assert!(
            cut.to_string()
                .starts_with(r"failed to build the permissions from the SDDL `D:P(A;;GA;;;WD)\0junk`"),
            "{cut}"
        );
    }

    #[skuld::test]
    fn a_nul_in_a_path_is_refused_for_a_directory_and_a_file() {
        let descriptor = Descriptor::from_sddl("D:P(A;;GA;;;WD)").unwrap();

        let dir = descriptor
            .create_each(&[PathBuf::from("a\0b")], &Judged::Unjudged)
            .unwrap_err();
        let crate::error::Error::Os { source, .. } = &dir else {
            panic!("expected the create's error, got {dir:?}");
        };
        let source = source.downcast_ref::<io::Error>().expect("an I/O error");
        assert_eq!(source.kind(), io::ErrorKind::InvalidInput);
        let file = descriptor.create_file(Path::new("a\0b")).unwrap_err();
        assert_eq!(file.kind(), io::ErrorKind::InvalidInput);
    }
}
