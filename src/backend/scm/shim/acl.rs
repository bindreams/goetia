//! The shim permission check: refuses a folder, or a host file in one, that an account other than
//! SYSTEM, Administrators or TrustedInstaller could tamper with, since the shim runs as
//! `LocalSystem` and whoever can replace its file owns the machine.
//!
//! The check is a static scan of the owner and DACL of the folder (or of the file and its folder)
//! and of every ancestor up to the volume root, over the path as given and over its final path
//! (links resolved). [`verdict`]
//! judges plain data (SIDs as bytes, masks as `u32`) and is unit-tested on every host; reading the
//! data and `FolderCheck` are Windows-only. What counts as a link, and how other reparse points
//! are read, is in `FolderCheck::check`.
//!
//! What is judged, per object, folders before files and each nearest the target first:
//! - an untrusted owner refuses (an owner can always change the DACL);
//! - a NULL DACL refuses (everyone has every right);
//! - an allow ACE that applies to the object, granting an untrusted account `WRITE_DAC`,
//!   `WRITE_OWNER`, `DELETE` or, on a directory, `FILE_DELETE_CHILD`, or, on a file,
//!   `FILE_WRITE_DATA` or `FILE_APPEND_DATA`, after generic rights are mapped, refuses. On a host file (a chain
//!   whose target is a file) so does `FILE_WRITE_ATTRIBUTES`, which lets its holder set a reparse point on it and
//!   make it a link to another program. A file's extended attributes (`FILE_WRITE_EA`) change neither its
//!   contents nor who may change it, so they are accepted. A host that is itself a link is refused where it is
//!   registered (`refuse_host_link`), not here. Inherit-only ACEs grant nothing here;
//! - on the folder goetia writes into ([`ObjectKind::TargetFolder`]: the target, the folder the target file is in,
//!   or a daemon's own log's), so does one granting `FILE_ADD_FILE`, `FILE_ADD_SUBDIRECTORY` or
//!   `FILE_WRITE_ATTRIBUTES`: while the folder is empty any one of them makes it a junction, and an added file can
//!   be a DLL the host loads or a link at a name goetia opens;
//! - on a link (a junction, a directory symlink), so does one granting any of those three: it retargets the link;
//! - an `OWNER RIGHTS` ACE grants the object's owner, so it is trusted where the owner is;
//! - deny ACEs are not credited, wherever they stand.
//!
//! Accounts that may add entries to a folder further up, or change its attributes, are accepted. Such a folder is
//! never empty: it holds the next folder on the way, which no untrusted account may delete or rename. A folder that
//! holds an entry cannot be made a junction. A target that does not exist is not judged as the folder goetia writes
//! into: its first existing ancestor stands for it, and goetia makes the target there. That ancestor may be empty and
//! an account may make it a junction, but under `Enable` goetia makes the first missing folder only in the folder the
//! check judged; with the check off, where its path leads (`Descriptor::create_each`).
//!
//! The same judgement serves a daemon's own `logs:` path, which the shim, running as the daemon's account,
//! appends to, refusing a link at its name ([`verdict`]'s `daemon`). The daemon's account is trusted beside the
//! three, since a writer that is the shim's own account gains nothing by redirecting its own appends.
#![cfg_attr(not(windows), allow(dead_code))]

mod difference;
#[cfg(windows)]
mod log;
mod powershell;
mod protected;

#[cfg(windows)]
pub(crate) use difference::differences;
#[cfg(windows)]
pub(crate) use log::check_log;
#[cfg(all(windows, any(test, feature = "testing")))]
pub(crate) use log::missing_folder_statements;
#[cfg(windows)]
pub(crate) use powershell::{moving_aside_command, restoring_command, taking_and_moving_aside_command};

use std::path::PathBuf;

#[cfg(windows)]
use crate::backend::scm::sid::sid_display;
use crate::backend::scm::sid::{Sid, administrators, everyone, owner_rights, system, trusted_installer};

#[cfg(windows)]
pub(crate) use protected::{DEFAULT_LOG_ACCESS, Descriptor, appeared, is_as_wanted, missing_components};
#[cfg(all(windows, test))]
pub(crate) use system::read_chain;
#[cfg(all(windows, any(test, feature = "testing")))]
#[doc(hidden)]
pub use system::{Dacl, kernel_object_dacl};
#[cfg(windows)]
pub(crate) use system::{
    ObjectId, display_path, file_id, file_owner, index_at, is_unreadable, kernel_object_owner, normalise as lexical,
    object_id, open as open_unfollowed, read_object, read_path, read_permissions, require_acls_under,
};

#[cfg(windows)]
use std::path::Path;

#[cfg(windows)]
use crate::backend::scm::manager::identity;
#[cfg(windows)]
use crate::error::{Error, FolderRole, Result};

/// The owner and DACL of one filesystem object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObjectSecurity {
    pub(crate) path: PathBuf,
    pub(crate) owner: Sid,
    /// Whether the DACL ignores what its parent would have it inherit.
    pub(crate) protected: bool,
    /// What it is, which decides what its rights mean: see [`verdict`].
    pub(crate) kind: ObjectKind,
    /// `None` is a NULL DACL, which grants everyone every right.
    pub(crate) dacl: Option<Vec<Ace>>,
}

/// What an object is, which decides the rights that count against it: see [`verdict`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectKind {
    /// A file, which an account can tamper with by writing it, changing its permissions, taking it over or
    /// deleting it, and a host file by changing its attributes too.
    File,
    /// A directory (or a link to one), which an account can tamper with by changing its permissions, taking it
    /// over, deleting or renaming it, or deleting or renaming entries in it.
    Folder,
    /// The directory goetia writes into: the target that is a directory, the one the target file is in, or the one a
    /// daemon's own log is looked up in, after links are followed. A [`Folder`](ObjectKind::Folder) in which no
    /// untrusted account may also add an entry (a link, hard link or junction at a name goetia opens, or a DLL beside
    /// the host) or change its attributes, since while it is empty either makes it a junction.
    TargetFolder,
    /// A directory that is a link (a junction, a directory symlink), read as itself on the way to a folder: a
    /// [`Folder`](ObjectKind::Folder) that no untrusted account may retarget.
    Link,
}

impl ObjectKind {
    fn is_folder(self) -> bool {
        self != Self::File
    }
}

/// An access-control entry that grants or denies a trustee a mask of rights. Ordered field by
/// field, which is what makes [`protected::is_as_wanted`] independent of the order of entries.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Ace {
    pub trustee: Sid,
    pub mask: u32,
    /// The ACE header's flags, of which `INHERIT_ONLY_ACE` ([`verdict`]) and `OBJECT_INHERIT_ACE` (the file a daemon's
    /// own log would be made as) are read.
    pub flags: u8,
    pub allow: bool,
    /// A callback entry: a condition follows its SID, which is not read, so [`verdict`] treats it
    /// as one that always applies. A conditional entry is not a plain one, but two conditional
    /// entries that differ only in their condition are the same to [`protected::is_as_wanted`].
    pub conditional: bool,
}

/// The first reason found to refuse a folder or a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unsafe {
    pub(crate) path: PathBuf,
    /// Who holds the right. A SID, not a name: naming it is a lookup, which `verdict` does not make.
    pub(crate) account: Sid,
    /// A verb phrase that `{account} can {right} it` completes.
    pub(crate) right: &'static str,
}

// The ACE header's flags.
const OBJECT_INHERIT_ACE: u8 = 0x01;
const CONTAINER_INHERIT_ACE: u8 = 0x02;
const NO_PROPAGATE_INHERIT_ACE: u8 = 0x04;
const INHERIT_ONLY_ACE: u8 = 0x08;
const INHERITED_ACE: u8 = 0x10;

const DELETE: u32 = 0x1_0000;
const WRITE_DAC: u32 = 0x4_0000;
const WRITE_OWNER: u32 = 0x8_0000;
const FILE_DELETE_CHILD: u32 = 0x40;
const FILE_WRITE_DATA: u32 = 0x2;
const FILE_APPEND_DATA: u32 = 0x4;
const FILE_ADD_FILE: u32 = 0x2;
const FILE_ADD_SUBDIRECTORY: u32 = 0x4;
const FILE_WRITE_ATTRIBUTES: u32 = 0x100;

// `FILE_GENERIC_MAPPING`'s generic rights, and what each maps to on a file or directory.
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_EXECUTE: u32 = 0x2000_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const FILE_GENERIC_READ: u32 = 0x12_0089;
const FILE_GENERIC_WRITE: u32 = 0x12_0116;
const FILE_GENERIC_EXECUTE: u32 = 0x12_00A0;
const FILE_ALL_ACCESS: u32 = 0x1F_01FF;

// What `Unsafe::right` says: a verb phrase that `{account} can {right} it` completes.
pub(crate) const OWN: &str = "own";
const DO_ANYTHING_TO: &str = "do anything to";
const BYPASS_ACCESS_CONTROL_ON: &str = "bypass access control on";
pub const CHANGE_PERMISSIONS_OF: &str = "change permissions of";
const TAKE_OWNERSHIP_OF: &str = "take ownership of";
const DELETE_OR_RENAME: &str = "delete or rename";
const DELETE_OR_RENAME_ENTRIES_IN: &str = "delete or rename entries in";
pub const WRITE_TO: &str = "write to";
pub const ADD_ENTRIES_TO: &str = "add entries to";
const MAKE_A_JUNCTION_OF: &str = "make a junction of";
const MAKE_A_LINK_OF: &str = "make a link of";
const RETARGET: &str = "retarget";

/// The rights that let an account replace what is in a folder, in the order they are reported.
const DIRECTORY_TAMPERING: [(u32, &str); 4] = [
    (WRITE_DAC, CHANGE_PERMISSIONS_OF),
    (WRITE_OWNER, TAKE_OWNERSHIP_OF),
    (DELETE, DELETE_OR_RENAME),
    (FILE_DELETE_CHILD, DELETE_OR_RENAME_ENTRIES_IN),
];

/// [`DIRECTORY_TAMPERING`], then the right to add an entry (a file, or a directory, which a link may be too), and the
/// right to change its attributes, which on an empty folder is enough to make it a junction: what is refused of the
/// folder goetia writes into ([`ObjectKind::TargetFolder`]).
const TARGET_FOLDER_TAMPERING: [(u32, &str); 6] = [
    DIRECTORY_TAMPERING[0],
    DIRECTORY_TAMPERING[1],
    DIRECTORY_TAMPERING[2],
    DIRECTORY_TAMPERING[3],
    (FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY, ADD_ENTRIES_TO),
    (FILE_WRITE_ATTRIBUTES, MAKE_A_JUNCTION_OF),
];

/// [`DIRECTORY_TAMPERING`], then the rights any one of which, on a handle to a link that is there, lets
/// `FSCTL_SET_REPARSE_POINT` retarget it and `FSCTL_DELETE_REPARSE_POINT` make it an empty folder (measured on a
/// junction and a directory symlink): what is refused of a link on any chain.
const LINK_TAMPERING: [(u32, &str); 5] = [
    DIRECTORY_TAMPERING[0],
    DIRECTORY_TAMPERING[1],
    DIRECTORY_TAMPERING[2],
    DIRECTORY_TAMPERING[3],
    (FILE_WRITE_ATTRIBUTES | FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY, RETARGET),
];

/// The rights that let an account change a file's contents, or take it away or hand it over, in the
/// order they are reported.
const FILE_TAMPERING: [(u32, &str); 4] = [
    (FILE_WRITE_DATA | FILE_APPEND_DATA, WRITE_TO),
    (WRITE_DAC, CHANGE_PERMISSIONS_OF),
    (WRITE_OWNER, TAKE_OWNERSHIP_OF),
    (DELETE, DELETE_OR_RENAME),
];

/// [`FILE_TAMPERING`], then the right to change its attributes, which lets `FSCTL_SET_REPARSE_POINT` make it a link to
/// another file: what is refused of a host file.
const HOST_FILE_TAMPERING: [(u32, &str); 5] = [
    FILE_TAMPERING[0],
    FILE_TAMPERING[1],
    FILE_TAMPERING[2],
    FILE_TAMPERING[3],
    (FILE_WRITE_ATTRIBUTES, MAKE_A_LINK_OF),
];

// verdict =============================================================================================================

/// Judges `chain` (the target first, then outward to the volume root) by the rules in the module
/// documentation. Each object is judged by its own kind: a file by [`FILE_TAMPERING`], or by [`HOST_FILE_TAMPERING`]
/// when the target is a file (a host), a folder by [`DIRECTORY_TAMPERING`], the folder goetia writes into by
/// [`TARGET_FOLDER_TAMPERING`], a link by [`LINK_TAMPERING`]. The folders are judged before any file, since a file inherits what its folder grants and the
/// folder is what to fix; each kind in the order of `chain`. `daemon` is the daemon's account, trusted beside the
/// fixed three; `None` for the shim's own folders. An `OWNER RIGHTS` entry grants the object's owner, so it is
/// trusted where the owner is.
pub(crate) fn verdict(chain: &[ObjectSecurity], daemon: Option<&Sid>) -> std::result::Result<(), Unsafe> {
    let trusted = |sid: &Sid| is_trusted(sid) || daemon == Some(sid);
    let host = chain.first().is_some_and(|target| target.kind == ObjectKind::File);
    let folders = chain.iter().filter(|object| object.kind.is_folder());
    let files = chain.iter().filter(|object| !object.kind.is_folder());
    for object in folders.chain(files) {
        let refuse = |account: &Sid, right: &'static str| Unsafe {
            path: object.path.clone(),
            account: account.clone(),
            right,
        };
        if !trusted(&object.owner) {
            return Err(refuse(&object.owner, OWN));
        }
        let Some(dacl) = &object.dacl else {
            return Err(refuse(&everyone(), DO_ANYTHING_TO));
        };
        let tampering: &[(u32, &str)] = match object.kind {
            ObjectKind::File if host => &HOST_FILE_TAMPERING,
            ObjectKind::File => &FILE_TAMPERING,
            ObjectKind::Folder => &DIRECTORY_TAMPERING,
            ObjectKind::Link => &LINK_TAMPERING,
            ObjectKind::TargetFolder => &TARGET_FOLDER_TAMPERING,
        };
        // `OWNER RIGHTS` stands for the object's owner, which is trusted by now.
        let applying = dacl
            .iter()
            .filter(|ace| ace.allow && ace.flags & INHERIT_ONLY_ACE == 0)
            .filter(|ace| ace.trustee != owner_rights() && !trusted(&ace.trustee));
        for ace in applying {
            let mask = map_generic(ace.mask);
            if let Some((_, right)) = tampering.iter().find(|(bit, _)| mask & bit != 0) {
                return Err(refuse(&ace.trustee, right));
            }
        }
    }
    Ok(())
}

/// Whether `sid` is one of the accounts nobody else can be told from: SYSTEM, Administrators and
/// TrustedInstaller. What may own or change a shim folder, and own the install lock.
pub(crate) fn is_trusted(sid: &Sid) -> bool {
    [system(), administrators(), trusted_installer()].contains(sid)
}

/// `mask` with each generic right replaced by the file rights it stands for.
fn map_generic(mask: u32) -> u32 {
    let mut mapped = mask & !(GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | GENERIC_ALL);
    for (generic, specific) in [
        (GENERIC_READ, FILE_GENERIC_READ),
        (GENERIC_WRITE, FILE_GENERIC_WRITE),
        (GENERIC_EXECUTE, FILE_GENERIC_EXECUTE),
        (GENERIC_ALL, FILE_ALL_ACCESS),
    ] {
        if mask & generic != 0 {
            mapped |= specific;
        }
    }
    mapped
}

/// The entries a file made in `folder` inherits, as they are on the file: each that is passed on to files, whether or
/// not it applies to the folder itself. `CREATOR OWNER` is kept, where Windows puts the account that makes the file.
fn inherited_by_files(folder: &ObjectSecurity) -> impl Iterator<Item = Ace> {
    let entries = folder.dacl.iter().flatten();
    entries
        .filter(|ace| ace.flags & OBJECT_INHERIT_ACE != 0)
        .map(|ace| Ace {
            flags: 0,
            ..ace.clone()
        })
}

// FolderCheck =========================================================================================================

/// Whether the manager checks the shim folder's permissions.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckPermissions {
    Enable,
    /// For a folder whose protection the caller guarantees some other way, and that of the links on the way to it. A
    /// `FolderCheck` in this mode judges nothing, and a folder made for the host is made where its path leads. No
    /// caller guarantees the folders under `%ProgramData%\Goetia`, so the callers that judge them always pass
    /// `Enable`.
    Disable,
}

/// Refuses a folder that an account other than SYSTEM, Administrators or TrustedInstaller could
/// tamper with. See the module documentation for what is judged.
#[cfg(windows)]
pub struct FolderCheck {
    mode: CheckPermissions,
}

/// What a [`FolderCheck`] judged, which the folders goetia makes under the path are made in
/// ([`Descriptor::create_each`]).
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Judged {
    /// The chain was judged, with the first existing folder of the path (the path itself, when it exists) where its
    /// links led: at this final path.
    At(PathBuf),
    /// Nothing was judged ([`CheckPermissions::Disable`]): the caller vouches for the folders and for the links on the
    /// way to them, and the first missing folder is made where its path leads.
    Unjudged,
}

/// Refuses a service host at `path` that is a link of any kind, a name-surrogate reparse point whether flagged as a
/// file or a directory ([`Error::ShimHostLink`]): goetia registers the file itself, whatever [`CheckPermissions`] is.
/// A host whose folder holds no such name, which the provider was to place, is [`Error::ShimHostMissing`], and one
/// whose type cannot be read (its folder among them, missing or unreachable) an error naming it: never a pass.
/// Reading the type takes only the right to read the host's attributes.
#[cfg(windows)]
pub(crate) fn refuse_host_link(path: &Path) -> Result<()> {
    let file = system::open_for(path, windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES).map_err(|e| {
        // Only the host's own name: a missing or unreachable folder on the way (`ERROR_PATH_NOT_FOUND`,
        // `ERROR_BAD_NETPATH`, also `NotFound`) is a failed read, not a host the provider did not place.
        if e.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND as i32) {
            Error::ShimHostMissing {
                path: path.to_path_buf(),
            }
        } else {
            Error::os_at("read the type of", path, e)
        }
    })?;
    if crate::backend::scm::link::is_link(&file).map_err(|e| Error::os_at("read the type of", path, e))? {
        return Err(Error::ShimHostLink {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

#[cfg(windows)]
impl FolderCheck {
    pub(crate) fn new(mode: CheckPermissions) -> Self {
        Self { mode }
    }

    /// [`FolderCheck::check`], saying what was judged, which a folder made under `path` is held to.
    pub(crate) fn judge(&self, path: &Path) -> Result<Judged> {
        if self.mode == CheckPermissions::Disable {
            return Ok(Judged::Unjudged);
        }
        let (chain, judged) = system::read_chain(path)?;
        verdict(&chain, None).map_err(Unsafe::into_error)?;
        Ok(Judged::At(judged))
    }

    /// `Ok` under [`Disable`](CheckPermissions::Disable), without reading anything. Otherwise
    /// reads `path`, a folder or a host file, and every ancestor, and refuses with [`Error::FolderUnsafe`]
    /// naming the first object and account found to be unsafe. A file is refused too when an untrusted
    /// account can write to it, change its attributes, its permissions or its owner, or delete it. A link at
    /// `path` is read as itself, and so is what it leads to. An object that cannot be read is an error, never a
    /// pass.
    ///
    /// A folder need not exist: its first existing ancestor stands for it, as a folder further up. A host
    /// file is checked once it exists: a missing one is taken for a folder.
    ///
    /// - A "link" is any name-surrogate reparse point (what [`std::fs::FileType::is_symlink`]
    ///   reports), so WSL and container links count as well as symlinks and junctions.
    /// - A link whose target `read_link` cannot read is an error, not a pass.
    /// - Any other reparse point (a cloud-sync placeholder, say) is judged by its own owner and
    ///   DACL; what a filter driver supplies behind it is not consulted.
    pub fn check(&self, path: &Path) -> Result<()> {
        self.judge(path).map(drop)
    }
}

#[cfg(windows)]
impl Unsafe {
    /// The error for this refusal of what the shim runs from or goetia reads back. An account with no name (a
    /// deleted one) is written as its SID.
    fn into_error(self) -> Error {
        self.into_error_as(FolderRole::Shim)
    }

    /// The error for this refusal, said for what the object is for.
    fn into_error_as(self, role: FolderRole) -> Error {
        Error::FolderUnsafe {
            account: account_name(&self.account),
            path: self.path,
            right: self.right,
            role: Box::new(role),
        }
    }
}

/// The name of the account `sid` is, or the SID's text when no account has it (a deleted one).
#[cfg(windows)]
pub(crate) fn account_name(sid: &Sid) -> String {
    identity::account_name_of_sid(sid).unwrap_or_else(|_| sid_display(sid))
}

// The filesystem ======================================================================================================

#[cfg(windows)]
mod system {
    use std::ffi::{OsString, c_void};
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::{Component, Path, PathBuf};

    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        GetSecurityInfo, SE_FILE_OBJECT, SE_KERNEL_OBJECT, SE_OBJECT_TYPE,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl,
        OWNER_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_ID_INFO, FILE_READ_ATTRIBUTES, FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        GetVolumeInformationByHandleW, READ_CONTROL,
    };

    use super::{Ace, BYPASS_ACCESS_CONTROL_ON, ObjectKind, ObjectSecurity, Sid, Unsafe, everyone};
    use crate::error::{Error, Result};

    // The ACE types a file's DACL can hold: allow and deny, plain or conditional. A conditional ACE
    // has an expression after its SID, which is not read: it is treated as if it always applies.
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_DENIED_ACE_TYPE: u8 = 1;
    const ACCESS_ALLOWED_CALLBACK_ACE_TYPE: u8 = 9;
    const ACCESS_DENIED_CALLBACK_ACE_TYPE: u8 = 10;

    /// A volume flag: it keeps ACLs. Without it no access control exists to check.
    const FILE_PERSISTENT_ACLS: u32 = 0x8;

    /// The security of `folder` and of everything it is reached through: the target first, then
    /// outward to the volume root. Holds each component of `folder` as given, each link among
    /// them read as itself, the components of every such link's target and of that target's own
    /// links in turn, and each component of the final path, once. A `folder` that does not exist
    /// is represented by its first existing ancestor, since a provider creates it with its own
    /// permissions. The first folder that is no link, the target's own or the one the target file is in after links
    /// are followed, is the [`ObjectKind::TargetFolder`]; for a target that does not exist there is none.
    ///
    /// Beside the chain, the final path it was judged at: that of `folder`, or of its first existing ancestor.
    pub(crate) fn read_chain(folder: &Path) -> Result<(Vec<ObjectSecurity>, PathBuf)> {
        let given = std::path::absolute(folder).map_err(|e| Error::os_at("resolve", folder, e))?;
        let start = first_existing(&given)?;
        let final_path = std::fs::canonicalize(&start).map_err(|e| Error::os_at("resolve", &start, e))?;
        let mut chain = read_chain_through(&start, &final_path)?;
        // The walk reads the target first, then what each link at it leads to, then the folders above.
        if start == given
            && let Some(target) = chain.iter_mut().find(|object| object.kind == ObjectKind::Folder)
        {
            target.kind = ObjectKind::TargetFolder;
        }
        Ok((chain, final_path))
    }

    /// [`read_chain`] of `given`, a folder that exists, judged at `final_path`, the final path a walk resolved it
    /// to: what is judged is the folder that walk found, whatever `given` leads to now.
    pub(super) fn read_chain_through(given: &Path, final_path: &Path) -> Result<Vec<ObjectSecurity>> {
        let mut walk = Walk::default();
        walk.add(given)?;
        walk.add(final_path)?;
        Ok(walk.chain)
    }

    /// `path` as it is shown and compared: a final path's `\\?\C:\` is `C:\` and its `\\?\UNC\` is
    /// `\\`, so it equals the path it was given as. Any other verbatim path (`\\?\Volume{..}\`) is
    /// kept, since without its prefix it would name something else. Only a label: open the path.
    pub(crate) fn display_path(path: &Path) -> PathBuf {
        const VERBATIM: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
        const UNC: [u16; 4] = [b'U' as u16, b'N' as u16, b'C' as u16, b'\\' as u16];
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        let Some(rest) = wide.strip_prefix(&VERBATIM) else {
            return path.to_path_buf();
        };
        if let Some(share) = rest.strip_prefix(&UNC) {
            let mut unc = vec![b'\\' as u16, b'\\' as u16];
            unc.extend_from_slice(share);
            return PathBuf::from(OsString::from_wide(&unc));
        }
        let drive = match rest {
            [letter, colon, ..] => {
                *colon == b':' as u16 && u8::try_from(*letter).is_ok_and(|b| b.is_ascii_alphabetic())
            }
            _ => false,
        };
        if drive {
            PathBuf::from(OsString::from_wide(rest))
        } else {
            path.to_path_buf()
        }
    }

    /// The first of `path` and its ancestors that exists.
    fn first_existing(path: &Path) -> Result<PathBuf> {
        for candidate in path.ancestors() {
            match open(candidate) {
                Ok(_) => return Ok(candidate.to_path_buf()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::os_at("read the permissions of", candidate, e)),
            }
        }
        Err(Error::os_at(
            "find an existing ancestor of",
            path,
            io::Error::from(io::ErrorKind::NotFound),
        ))
    }

    /// Which object a handle is open on, which no spelling of a path changes: by the file ID, or by
    /// the older file index where the volume has no file ID. The forms never compare equal, since a
    /// file index and a file ID can hold the same numbers and name two objects.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum ObjectId {
        /// The volume's 64-bit serial number and the file's 128-bit ID.
        Id { volume: u64, id: [u8; 16] },
        /// The volume's 32-bit serial number and the file's 64-bit index.
        Index { volume: u32, index: u64 },
    }

    /// The chain being read, and the objects in it.
    #[derive(Default)]
    struct Walk {
        chain: Vec<ObjectSecurity>,
        seen: Vec<ObjectId>,
    }

    impl Walk {
        /// Adds `path` and each of its ancestors, nearest first, unless the walk has the object
        /// already. A component that is a link also adds its target's chain, and a link already
        /// seen is not followed again, which ends a loop of links. Opens each component by the
        /// path it was given (a final path is verbatim, and without the prefix Win32 would
        /// rewrite some names); the path is only the object's label.
        fn add(&mut self, path: &Path) -> Result<()> {
            for component in path.ancestors() {
                let file = open(component).map_err(|e| Error::os_at("read the permissions of", component, e))?;
                let shown = display_path(component);
                // First: a volume without ACLs may not answer for identity either.
                require_acls(file.as_raw_handle() as HANDLE, &shown)?;
                let id = object_id(&file).map_err(|e| Error::os_at("identify", component, e))?;
                if self.seen.contains(&id) {
                    continue;
                }
                self.seen.push(id);
                let mut object = read_object(&file, shown)?;
                let is_link = file
                    .metadata()
                    .map_err(|e| Error::os_at("read the type of", component, e))?
                    .file_type()
                    .is_symlink();
                if is_link && object.kind == ObjectKind::Folder {
                    object.kind = ObjectKind::Link;
                }
                self.chain.push(object);
                if is_link {
                    let target = link_target(component)?;
                    self.add(&target)?;
                }
            }
            Ok(())
        }
    }

    /// The object `file` is open on. A volume or server that has no file ID (FAT, some SMB
    /// shares) is identified by the older volume serial and file index. `file` must be open with
    /// `FILE_READ_ATTRIBUTES`.
    pub(crate) fn object_id(file: &File) -> io::Result<ObjectId> {
        identity_of(file_id(file), || file_index(file))
    }

    /// `by_id`, or when it failed, `by_index`; an error only when both did.
    ///
    /// The fallback is meant for volumes that have no file ID, but it fires on any error of
    /// `by_id`. An object can then be keyed twice, once by each form, and the walk reads it twice:
    /// one extra read. Keys of different forms never match, so no other object is skipped for it.
    pub(super) fn identity_of(
        by_id: io::Result<ObjectId>,
        by_index: impl FnOnce() -> io::Result<ObjectId>,
    ) -> io::Result<ObjectId> {
        by_id.or_else(|_| by_index())
    }

    /// The volume and file ID of what `file` is open on, which no rename or replacement of its name changes.
    pub(crate) fn file_id(file: &File) -> io::Result<ObjectId> {
        let mut info = FILE_ID_INFO {
            VolumeSerialNumber: 0,
            FileId: Default::default(),
        };
        // SAFETY: `file` is open with `FILE_READ_ATTRIBUTES`; `info` is a `FILE_ID_INFO` and the
        // size passed is its own.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle() as HANDLE,
                FileIdInfo,
                std::ptr::addr_of_mut!(info).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(ObjectId::Id {
            volume: info.VolumeSerialNumber,
            id: info.FileId.Identifier,
        })
    }

    /// The object at `path` by the volume's serial number and the file's index, which no spelling of the path
    /// changes (a share's, an 8.3 name's, a link's). A link is read as itself, not followed. The path is opened for
    /// no access, with backup semantics (so a folder opens), as `std::fs::canonicalize` opens it: an object whose
    /// permissions or attributes the caller may not read still has an identity.
    pub(crate) fn index_at(path: &Path) -> io::Result<ObjectId> {
        let file = OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        file_index(&file)
    }

    fn file_index(file: &File) -> io::Result<ObjectId> {
        // SAFETY: an all-zero `BY_HANDLE_FILE_INFORMATION` is a valid value of plain integers.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `file` is an open handle (any access); `info` is a valid out-pointer.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(ObjectId::Index {
            volume: info.dwVolumeSerialNumber,
            index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        })
    }

    /// Where the link at `link` leads, as one hop, with `.` and `..` applied lexically. A relative
    /// target is resolved against the final path of the link's parent, since a link on the way to
    /// `link` can lead the parent elsewhere than its spelling suggests. A target with a drive and
    /// no root (`C:foo`) is refused: it means the current directory of that drive in the process
    /// that follows the link, which is not this one. A verbatim target is kept as it is, since
    /// the system does not interpret `..` in one.
    fn link_target(link: &Path) -> Result<PathBuf> {
        let target = std::fs::read_link(link).map_err(|e| Error::os_at("read the link", link, e))?;
        resolve_target(link, target, || {
            let parent = link.parent().unwrap_or(link);
            std::fs::canonicalize(parent).map_err(|e| Error::os_at("resolve", parent, e))
        })
    }

    /// [`link_target`] over the target as read; `parent_final` gives the final path of the link's
    /// parent, and is asked for only when the target is relative.
    pub(super) fn resolve_target(
        link: &Path,
        target: PathBuf,
        parent_final: impl FnOnce() -> Result<PathBuf>,
    ) -> Result<PathBuf> {
        if target.is_absolute() {
            return Ok(match target.components().next() {
                Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim() => target,
                _ => normalise(&target),
            });
        }
        if !target.has_root() && matches!(target.components().next(), Some(Component::Prefix(_))) {
            return Err(Error::os_at(
                "follow the link",
                link,
                io::Error::other(format!(
                    "its target {} is relative to the current directory of a drive, which the process that follows it decides",
                    target.display()
                )),
            ));
        }
        Ok(normalise(&parent_final()?.join(target)))
    }

    /// `path` with its `.` and `..` components applied lexically.
    pub(crate) fn normalise(path: &Path) -> PathBuf {
        let mut resolved = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    resolved.pop();
                }
                other => resolved.push(other),
            }
        }
        resolved
    }

    /// Opens `path` for its security alone. A link is opened as itself, not followed.
    pub(crate) fn open(path: &Path) -> io::Result<File> {
        open_for(path, READ_CONTROL | FILE_READ_ATTRIBUTES)
    }

    /// Opens `path` for `access`. A link is opened as itself, not followed.
    pub(super) fn open_for(path: &Path, access: u32) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(access)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }

    /// What `GetSecurityInfo` returned for one object. Each of the owner and the DACL is there only
    /// when [`security_info`] was asked for it, and null otherwise. They point into a descriptor the
    /// call allocated and this frees on drop.
    struct SecurityInfo {
        owner: PSID,
        dacl: *mut ACL,
        descriptor: *mut c_void,
    }

    impl Drop for SecurityInfo {
        fn drop(&mut self) {
            // SAFETY: `descriptor` is null (a failed call allocated nothing, and `LocalFree` ignores
            // null) or was allocated by `GetSecurityInfo`, and is freed once, here, after the last read
            // of what points into it.
            unsafe {
                LocalFree(self.descriptor);
            }
        }
    }

    /// The parts `information` asks for (the owner, the DACL or both) of `handle`, an open object
    /// of `kind` with `READ_CONTROL`; a part not asked for is null in the result. `what` and `label`
    /// stand for the call and the object in an error.
    fn security_info(
        handle: HANDLE,
        kind: SE_OBJECT_TYPE,
        information: u32,
        what: &str,
        label: &Path,
    ) -> Result<SecurityInfo> {
        let mut info = SecurityInfo {
            owner: std::ptr::null_mut(),
            dacl: std::ptr::null_mut(),
            descriptor: std::ptr::null_mut(),
        };
        let wants_owner = information & OWNER_SECURITY_INFORMATION != 0;
        let wants_dacl = information & DACL_SECURITY_INFORMATION != 0;
        // SAFETY: `handle` is open with `READ_CONTROL` for the call; the out-pointers are valid
        // lvalues of `info`, which frees the descriptor `descriptor` receives, and the owner's and
        // the DACL's are null when not asked for.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                kind,
                information,
                if wants_owner {
                    &mut info.owner
                } else {
                    std::ptr::null_mut()
                },
                std::ptr::null_mut(),
                if wants_dacl {
                    &mut info.dacl
                } else {
                    std::ptr::null_mut()
                },
                std::ptr::null_mut(),
                &mut info.descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(Error::os_at(what, label, io::Error::from_raw_os_error(status as i32)));
        }
        Ok(info)
    }

    /// The owner and DACL of the object at `path` alone, on a volume that keeps ACLs. A link at `path`
    /// is read as itself, not what it leads to.
    pub(crate) fn read_path(path: &Path) -> Result<ObjectSecurity> {
        let file = open(path).map_err(|e| Error::os_at("read the permissions of", path, e))?;
        let shown = display_path(path);
        require_acls(file.as_raw_handle() as HANDLE, &shown)?;
        read_object(&file, shown)
    }

    /// The owner and DACL of what is to be a folder of goetia's own, on a volume that keeps ACLs, and the types of the
    /// entries goetia does not know, which the DACL leaves out. `file` is `folder` as
    /// [`open_to_read_permissions`](crate::backend::scm::dir::open_to_read_permissions) opened it. The result's `kind`
    /// is `Folder` whatever is there.
    pub(crate) fn read_permissions(file: &File, folder: &Path) -> Result<(ObjectSecurity, Vec<u8>)> {
        let handle = file.as_raw_handle() as HANDLE;
        let shown = display_path(folder);
        require_acls(handle, &shown)?;
        let info = owner_and_dacl(handle, &shown)?;
        let mut unknown = Vec::new();
        let listing = &mut |kind| {
            unknown.push(kind);
            Ok(())
        };
        // SAFETY: `owner` and `dacl` point into `descriptor`, which `info` keeps live.
        let security = unsafe {
            describe(
                info.descriptor,
                info.owner,
                info.dacl,
                shown,
                ObjectKind::Folder,
                listing,
            )?
        };
        Ok((security, unknown))
    }

    fn owner_and_dacl(handle: HANDLE, path: &Path) -> Result<SecurityInfo> {
        security_info(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            "read the permissions of",
            path,
        )
    }

    /// The owner and DACL of an object on a volume that keeps ACLs ([`require_acls`]).
    pub(crate) fn read_object(file: &File, path: PathBuf) -> Result<ObjectSecurity> {
        let info = owner_and_dacl(file.as_raw_handle() as HANDLE, &path)?;
        let kind = file.metadata().map(|metadata| {
            if std::os::windows::fs::MetadataExt::file_attributes(&metadata) & FILE_ATTRIBUTE_DIRECTORY != 0 {
                ObjectKind::Folder
            } else {
                ObjectKind::File
            }
        });
        match kind {
            // SAFETY: `owner` and `dacl` point into `descriptor`, which `info` keeps live.
            Ok(kind) => unsafe {
                let refuse = &mut refuse_unknown(&path);
                describe(info.descriptor, info.owner, info.dacl, path.clone(), kind, refuse)
            },
            Err(e) => Err(Error::os_at("read the type of", path, e)),
        }
    }

    /// The owner of the kernel object `handle` (a mutex, say), which must be open with
    /// `READ_CONTROL`. The DACL is not read, so what is unreadable in it cannot fail this. `name`
    /// stands for the object in an error.
    pub(crate) fn kernel_object_owner(handle: HANDLE, name: &Path) -> Result<Sid> {
        owner_of(handle, SE_KERNEL_OBJECT, name)
    }

    /// The owner of the file or directory `file` is open on, which must be open with `READ_CONTROL` ([`open`]). The
    /// DACL is not read, so what is unreadable in it cannot fail this. `path` stands for it in an error.
    pub(crate) fn file_owner(file: &File, path: &Path) -> Result<Sid> {
        owner_of(file.as_raw_handle() as HANDLE, SE_FILE_OBJECT, path)
    }

    /// The owner of `handle`, an open object of `kind` with `READ_CONTROL`. `name` stands for it in an error.
    fn owner_of(handle: HANDLE, kind: SE_OBJECT_TYPE, name: &Path) -> Result<Sid> {
        let info = security_info(handle, kind, OWNER_SECURITY_INFORMATION, "read the owner of", name)?;
        // SAFETY: `owner` points into `descriptor`, which `info` keeps live.
        unsafe { copy_sid(info.owner, "read the owner of", name) }
    }

    /// A DACL as read.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Dacl {
        /// Whether it ignores what a parent would have it inherit.
        pub protected: bool,
        /// `None` is a NULL DACL, which grants everyone every right.
        pub aces: Option<Vec<Ace>>,
    }

    /// The DACL of the kernel object `handle`, which must be open with `READ_CONTROL`. The owner
    /// is not read. `name` stands for the object in an error.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn kernel_object_dacl(handle: HANDLE, name: &Path) -> Result<Dacl> {
        let info = security_info(
            handle,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            "read the permissions of",
            name,
        )?;
        // SAFETY: `descriptor` is live, and `dacl` points into it.
        let protected = unsafe { is_protected(info.descriptor, name)? };
        // SAFETY: as above.
        let aces = unsafe { parse_dacl(info.dacl, name, &mut refuse_unknown(name))? };
        Ok(Dacl { protected, aces })
    }

    /// Copies the owner, the DACL and whether it is protected out of a security descriptor of an object of `kind`.
    /// `unknown` decides on each entry of a type goetia does not know, as [`parse_dacl`] says.
    ///
    /// # Safety
    /// `descriptor` is a live security descriptor, and `owner` and `dacl` point into it (the DACL
    /// null for a NULL DACL).
    pub(super) unsafe fn describe(
        descriptor: *mut c_void,
        owner: PSID,
        dacl: *mut ACL,
        path: PathBuf,
        kind: ObjectKind,
        unknown: &mut dyn FnMut(u8) -> Result<()>,
    ) -> Result<ObjectSecurity> {
        // SAFETY: the caller's contract covers `descriptor`.
        let protected = unsafe { is_protected(descriptor, &path)? };
        // SAFETY: the caller's contract covers `owner` and `dacl`.
        let (owner, dacl) = unsafe { parse(owner, dacl, &path, unknown)? };
        Ok(ObjectSecurity {
            path,
            owner,
            protected,
            kind,
            dacl,
        })
    }

    /// Whether the DACL of `descriptor` is protected.
    ///
    /// # Safety
    /// `descriptor` is a live security descriptor.
    unsafe fn is_protected(descriptor: *mut c_void, path: &Path) -> Result<bool> {
        let mut control: u16 = 0;
        let mut revision: u32 = 0;
        // SAFETY: the caller's contract covers `descriptor`; the out-pointers are valid lvalues.
        if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0 {
            return Err(Error::os_at(
                "read the permissions of",
                path,
                io::Error::last_os_error(),
            ));
        }
        Ok(control & SE_DACL_PROTECTED != 0)
    }

    /// Refuses a volume that keeps no ACLs, where every account can do anything.
    fn require_acls(handle: HANDLE, path: &Path) -> Result<()> {
        let mut flags: u32 = 0;
        // SAFETY: `handle` is open; the one out-pointer asked for is a valid `u32`, and the rest
        // are null with zero lengths.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut flags,
                std::ptr::null_mut(),
                0,
            )
        };
        if ok == 0 {
            return Err(Error::os_at("read the volume of", path, io::Error::last_os_error()));
        }
        if flags & FILE_PERSISTENT_ACLS == 0 {
            return Err(Unsafe {
                path: path.to_path_buf(),
                account: everyone(),
                right: BYPASS_ACCESS_CONTROL_ON,
            }
            .into_error());
        }
        Ok(())
    }

    /// What a read of an object's owner or permissions fails with when the object holds something
    /// goetia cannot read (an entry of a type it does not know, an account that is no SID), as opposed to
    /// the system failing to answer. Carried as the error's source; see [`is_unreadable`].
    #[derive(Debug)]
    struct Unreadable(String);

    impl std::fmt::Display for Unreadable {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl std::error::Error for Unreadable {}

    fn unreadable(verb: &str, path: &Path, what: String) -> Error {
        Error::os_at(verb, path, Unreadable(what))
    }

    /// Whether `error` is a read of an object's owner or permissions that failed because the object
    /// holds something goetia cannot read, which says something about the object; any other failure says nothing.
    pub(crate) fn is_unreadable(error: &Error) -> bool {
        matches!(error, Error::Os { source, .. } if source.is::<Unreadable>())
    }

    /// Refuses with [`Unsafe`]'s error when the volume of `dir`, or of its first existing ancestor,
    /// keeps no ACLs: on it no owner or permissions can be set or read back.
    pub(crate) fn require_acls_under(dir: &Path) -> Result<()> {
        let given = std::path::absolute(dir).map_err(|e| Error::os_at("resolve", dir, e))?;
        let start = first_existing(&given)?;
        let file = open(&start).map_err(|e| Error::os_at("read the permissions of", &start, e))?;
        require_acls(file.as_raw_handle() as HANDLE, &display_path(&start))
    }

    /// Copies the owner and the entries out of a security descriptor.
    ///
    /// # Safety
    /// `owner` and `dacl` are what `GetSecurityInfo` returned, and the descriptor they point into
    /// is live.
    pub(super) unsafe fn parse(
        owner: PSID,
        dacl: *mut ACL,
        path: &Path,
        unknown: &mut dyn FnMut(u8) -> Result<()>,
    ) -> Result<(Sid, Option<Vec<Ace>>)> {
        // SAFETY: the caller's contract covers `owner`.
        let owner = unsafe { copy_sid(owner, "read the permissions of", path)? };
        // SAFETY: the caller's contract covers `dacl`.
        let aces = unsafe { parse_dacl(dacl, path, unknown)? };
        Ok((owner, aces))
    }

    /// What [`parse_dacl`] makes of an entry of an unknown type where the entries are to be judged: an error for
    /// `path` ([`is_unreadable`]).
    pub(super) fn refuse_unknown(path: &Path) -> impl FnMut(u8) -> Result<()> {
        move |kind| {
            Err(unreadable(
                "read the permissions of",
                path,
                format!("an entry of type {kind}, which goetia cannot read"),
            ))
        }
    }

    /// Copies the entries out of a DACL, `None` for a NULL one. An entry of a type goetia does not know is left out
    /// when `unknown`, handed the type, returns `Ok`.
    ///
    /// # Safety
    /// `dacl` is what `GetSecurityInfo` returned, and the descriptor it points into is live.
    unsafe fn parse_dacl(
        dacl: *mut ACL,
        path: &Path,
        unknown: &mut dyn FnMut(u8) -> Result<()>,
    ) -> Result<Option<Vec<Ace>>> {
        if dacl.is_null() {
            return Ok(None);
        }
        // SAFETY: `dacl` is non-null and live, so its header is readable.
        let count = unsafe { (*dacl).AceCount };
        let mut aces = Vec::with_capacity(usize::from(count));
        for index in 0..u32::from(count) {
            let mut ace: *mut c_void = std::ptr::null_mut();
            // SAFETY: `dacl` is live and `index` is below its entry count; `ace` is a valid out-pointer.
            if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
                return Err(Error::os_at(
                    "read the permissions of",
                    path,
                    io::Error::last_os_error(),
                ));
            }
            // SAFETY: `GetAce` returned a pointer to an entry inside `dacl`, whose every type read
            // here begins with the header, the mask and then the trustee's SID.
            let (header, mask, trustee) = unsafe {
                let body = ace as *const ACCESS_ALLOWED_ACE;
                (
                    *(ace as *const ACE_HEADER),
                    (*body).Mask,
                    std::ptr::addr_of!((*body).SidStart) as PSID,
                )
            };
            let (allow, conditional) = match header.AceType {
                ACCESS_ALLOWED_ACE_TYPE => (true, false),
                ACCESS_ALLOWED_CALLBACK_ACE_TYPE => (true, true),
                ACCESS_DENIED_ACE_TYPE => (false, false),
                ACCESS_DENIED_CALLBACK_ACE_TYPE => (false, true),
                other => {
                    unknown(other)?;
                    continue;
                }
            };
            aces.push(Ace {
                // SAFETY: `trustee` points at the SID inside the entry just read.
                trustee: unsafe { copy_sid(trustee, "read the permissions of", path)? },
                mask,
                flags: header.AceFlags,
                allow,
                conditional,
            });
        }
        Ok(Some(aces))
    }

    /// The bytes of the SID at `sid`, or an error that `verb`s `path` when it is null or not a valid SID.
    ///
    /// # Safety
    /// As [`sid::copy_sid`](crate::backend::scm::sid::copy_sid).
    pub(super) unsafe fn copy_sid(sid: PSID, verb: &str, path: &Path) -> Result<Sid> {
        // SAFETY: the caller's contract is `sid::copy_sid`'s.
        unsafe { crate::backend::scm::sid::copy_sid(sid) }
            .ok_or_else(|| unreadable(verb, path, "an account that is not a valid SID".to_string()))
    }
}

#[cfg(test)]
#[path = "acl_tests.rs"]
pub(in crate::backend::scm) mod acl_tests;
