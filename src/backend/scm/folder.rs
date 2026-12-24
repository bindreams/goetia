//! The machine's well-known folders, as Windows names them. Their locations can be moved, so they
//! are asked for, never built from an environment variable a process may have changed.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramData, SHGetKnownFolderPath};
use windows_sys::core::GUID;

use super::dir::{ParentDir, open_to_read_permissions};
use super::link::reparse_tag;
use super::shim::acl::{
    Descriptor, Judged, ObjectKind, ObjectSecurity, Unsafe, account_name, appeared, differences, display_path,
    file_owner, is_as_wanted, is_trusted, is_unreadable, missing_components, moving_aside_command, open_unfollowed,
    read_permissions, require_acls_under, restoring_command, verdict,
};
use super::sid::administrators;
use super::wide::units_until_nul;
use crate::error::{Error, OwnFolderFound, OwnFolderKind, OwnFolderRemedy, Result};

/// The machine's `%ProgramData%`: where goetia keeps what its services and tasks write (the shim's
/// log, the run records). The one answer to the question; nothing else reads the environment for it.
pub(crate) fn program_data() -> Result<PathBuf> {
    known_folder(&FOLDERID_ProgramData, "%ProgramData%")
}

/// `<program_data>\Goetia`: the folder that holds goetia's own folders.
pub(crate) fn goetia_folder(program_data: &Path) -> PathBuf {
    program_data.join("Goetia")
}

/// `<program_data>\Goetia\logs`: where the shim writes a daemon's default log.
pub(crate) fn logs_folder(program_data: &Path) -> PathBuf {
    goetia_folder(program_data).join("logs")
}

/// A folder goetia makes for itself under `%ProgramData%`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnFolder {
    /// [`goetia_folder`].
    Goetia,
    /// [`logs_folder`].
    Logs,
    /// `Goetia\runs`: what holds the run records of every task.
    Runs,
}

impl OwnFolder {
    pub(crate) fn path(self, program_data: &Path) -> PathBuf {
        match self {
            Self::Goetia => goetia_folder(program_data),
            Self::Logs => logs_folder(program_data),
            Self::Runs => goetia_folder(program_data).join("runs"),
        }
    }

    /// The owner and permissions goetia makes it with.
    pub(crate) fn descriptor(self) -> Result<Descriptor> {
        match self {
            Self::Goetia | Self::Runs => Descriptor::for_folder(),
            Self::Logs => Descriptor::for_logs(),
        }
    }

    /// The folder of goetia's own it is in, if any, and then itself.
    fn outermost_first(self) -> &'static [OwnFolder] {
        match self {
            Self::Goetia => &[Self::Goetia],
            Self::Logs => &[Self::Goetia, Self::Logs],
            Self::Runs => &[Self::Goetia, Self::Runs],
        }
    }
}

/// Makes `Goetia` and `Goetia\logs` under `program_data`. `Goetia` is made with [`Descriptor::for_folder`]
/// (protected; SYSTEM and Administrators full control, Everyone read and execute), so that no other account can add
/// to it or change its attributes, which while it is empty makes it a junction; `logs` with
/// [`Descriptor::for_logs`] (protected, SYSTEM and Administrators alone): the shims' default logs are in it, which an
/// account that could list it or add to it could read or tamper with. One that is there and is not as that makes it
/// is refused ([`ensure_as_made`]). Only an elevated install makes them: a shim that creates them runs as the
/// daemon's account, which would own them, and a standard user can make either first, as `%ProgramData%`
/// lets any user create a folder.
///
/// Each folder is judged by `judge` before it is made and after, so that what a folder inherits from
/// its ancestors is judged once it is there, and what it is left as is judged whichever step found
/// it. A missing `Goetia` is made in the folder that judgement judged ([`Judged`]), and a missing `logs` in `Goetia`
/// itself, never through a link ([`ensure_as_made`]). One that appears while its parent is judged is held to how it is
/// made, and one that appears after that (as it is made) is refused, never adopted. One that is there is held to how it
/// is made before it is judged, so that one made otherwise (an older goetia's) is refused as not as made, not for the
/// rights it holds. Call it from every elevated write that registers a shim.
pub(crate) fn make_goetia_folders(program_data: &Path, judge: impl Fn(&Path) -> Result<Judged>) -> Result<()> {
    goetia_folders(program_data, judge, Making::Make).map(drop)
}

/// Whether a judgement of goetia's folders makes the folders that are missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Making {
    /// Makes them: the install's.
    Make,
    /// Makes nothing: a caller that only reads the records under them judges first. When `Goetia` and `runs` are
    /// both there and goetia's ([`FolderOwnership::Goetias`]), the verdict is the one `Make` would reach for them;
    /// otherwise nothing is judged, and a trusted `Goetia` with no `runs` is [`FolderOutcome::Absent`] unjudged: it
    /// holds no records.
    Nothing,
}

/// How a judgement of goetia's folders went. Under [`Making::Make`] it is always `Present`: what was missing was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FolderOutcome {
    /// The folders that hold records are there, and each that is there passed.
    Present,
    /// A folder that holds records is not there, and nothing was made ([`Making::Nothing`]): nothing is under it.
    Absent,
    /// A folder that holds records is not goetia's ([`FolderOwnership::Foreign`]), and nothing under it was judged or
    /// read ([`Making::Nothing`]).
    Foreign,
}

/// Whose a folder that holds records is, as the folder itself says: read before anything is followed through it, so
/// that what a standard user put there (a link to nowhere, a folder of their own) is not followed or judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FolderOwnership {
    /// Nothing is there, so no records are under it.
    Missing,
    /// Not goetia's: a link or any other reparse point, something that is no directory, a directory whose owner is
    /// not SYSTEM, Administrators or TrustedInstaller, or one that may not be opened (access denied). Goetia makes its
    /// folders owned by Administrators, who may always open them, and never a link. An owner read that fails once
    /// the folder is open is an error, not this.
    Foreign,
    /// A directory a trusted account owns: goetia's, whose chain is judged in full.
    Goetias,
}

/// [`FolderOwnership`] of `folder`, which is opened without following a link at it. Its DACL is not read. A folder
/// whose delete is pending cannot be opened (access denied) and is [`FolderOwnership::Foreign`]: it is going. Any other
/// failure to read it is an error.
pub(crate) fn ownership(folder: &Path) -> Result<FolderOwnership> {
    let file = match open_unfollowed(folder) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(FolderOwnership::Missing),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(FolderOwnership::Foreign),
        Err(e) => return Err(Error::os_at("read the owner of", folder, e)),
    };
    let reparse = reparse_tag(&file).map_err(|e| Error::os_at("read the type of", folder, e))?;
    let directory = file
        .metadata()
        .map_err(|e| Error::os_at("read the type of", folder, e))?
        .is_dir();
    if reparse.is_some() || !directory || !is_trusted(&file_owner(&file, folder)?) {
        return Ok(FolderOwnership::Foreign);
    }
    Ok(FolderOwnership::Goetias)
}

/// [`make_goetia_folders`] with `making` saying what becomes of a missing folder; one that is there is judged and
/// held to what it would have been made as in either mode, with the same error. Under [`Making::Nothing`], `Goetia`
/// missing is [`FolderOutcome::Absent`], and `logs`, which holds no records, is not judged.
pub(crate) fn goetia_folders(
    program_data: &Path,
    judge: impl Fn(&Path) -> Result<Judged>,
    making: Making,
) -> Result<FolderOutcome> {
    let found = judged(program_data, OwnFolder::Goetia, &judge, making)?;
    if found == FolderOutcome::Absent || making == Making::Nothing {
        return Ok(found);
    }
    judged(program_data, OwnFolder::Logs, &judge, making)
}

/// [`ensure_as_made`] of `own`, which `judge` judges after, and which must sit on a volume that keeps permissions.
fn judged(
    program_data: &Path,
    own: OwnFolder,
    judge: &impl Fn(&Path) -> Result<Judged>,
    making: Making,
) -> Result<FolderOutcome> {
    let outcome = ensure_as_made(program_data, own, making, judge)?;
    judge_own(program_data, own, judge)?;
    Ok(outcome)
}

/// Makes `own` under `program_data`, whose parent exists, when it is missing; one that is there must be a folder as
/// goetia makes it (owner, protection and entries) or it is refused ([`Error::FolderNotAsMade`]). A folder
/// is never repaired or adopted, and one that appears after it was found missing is refused. A missing folder is
/// judged by `judge` first ([`judge_own`]), which judges the folder it is made in, so that nothing is made under a
/// folder that does not pass; one that appears while it is judged is held to how goetia makes it. `Goetia` is made in
/// that folder as judged ([`Judged`]). `logs` and `runs` are made in `Goetia` opened without following a link, and a
/// link there is [`Error::OwnFolderLink`]: an account with a handle from before `Goetia` was goetia's can make it one
/// while it is empty, and the judgement passes where the link leads. Under [`Making::Nothing`] a folder that is missing
/// is [`FolderOutcome::Absent`]: none is judged or made.
pub(crate) fn ensure_as_made(
    program_data: &Path,
    own: OwnFolder,
    making: Making,
    judge: &impl Fn(&Path) -> Result<Judged>,
) -> Result<FolderOutcome> {
    let folder = own.path(program_data);
    if missing_components(&folder)?.is_empty() {
        return held_as_made(program_data, own);
    }
    if making == Making::Nothing {
        return Ok(FolderOutcome::Absent);
    }
    let parent = judge_own(program_data, own, judge)?;
    require_acls_under(&folder)?;
    let missing = missing_components(&folder)?;
    if missing.is_empty() {
        return held_as_made(program_data, own);
    }
    let descriptor = own.descriptor()?;
    match own {
        OwnFolder::Goetia => descriptor.create_each(&missing, &parent)?,
        OwnFolder::Logs | OwnFolder::Runs => {
            let name = folder.file_name().expect("`logs` and `runs` are names in `Goetia`");
            ParentDir::open_own(&goetia_folder(program_data), OwnFolderKind::Goetia)?
                .create(name, &descriptor)
                .map_err(appeared)?;
        }
    }
    Ok(FolderOutcome::Present)
}

/// `judge`'s judgement of `own`. Where it refuses something on the way (unsafe, denied or unreadable), `own` and the
/// folder of goetia's it is in, each if it is there, are first held to how goetia makes them, so that one changed since
/// is refused as not as made; otherwise `judge`'s error stands. The outer one comes first, because a denial may come
/// from it.
fn judge_own(program_data: &Path, own: OwnFolder, judge: &impl Fn(&Path) -> Result<Judged>) -> Result<Judged> {
    judge(&own.path(program_data)).or_else(|e| {
        if matches!(e, Error::FolderUnsafe { .. }) || is_denied(&e) || is_unreadable(&e) {
            for &own in own.outermost_first() {
                if missing_components(&own.path(program_data))?.is_empty() {
                    held_as_made(program_data, own)?;
                }
            }
        }
        Err(e)
    })
}

/// Whether `error` is a failure of an OS call that was denied access.
fn is_denied(error: &Error) -> bool {
    matches!(error, Error::Os { .. }) && error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
}

/// `Present` when `own`, which is there, is a folder as goetia makes it (owner, protection and entries), and
/// [`Error::FolderNotAsMade`] when it is not, or when its owner and permissions may not be read (access denied). A link
/// or a file is refused whatever its owner and permissions: the command a refusal prints gives goetia's to a link that
/// took the folder's place. `logs` and `runs` are opened in `Goetia` itself, where a link is [`Error::OwnFolderLink`]: one
/// it became, while it was empty, may lead to a folder that holds them as goetia makes them. Reads only.
fn held_as_made(program_data: &Path, own: OwnFolder) -> Result<FolderOutcome> {
    let folder = own.path(program_data);
    let type_unread = |e| Error::os_at("read the type of", &folder, e);
    let wanted = own.descriptor()?;
    let expected = wanted.wanted()?;
    let opened = match own {
        OwnFolder::Goetia => open_to_read_permissions(&folder),
        OwnFolder::Logs | OwnFolder::Runs => {
            let name = folder.file_name().expect("`logs` and `runs` are names in `Goetia`");
            ParentDir::open_own(&goetia_folder(program_data), OwnFolderKind::Goetia)?.open_to_read_permissions(name)
        }
    };
    let (read, metadata) = match opened {
        Ok(file) => {
            let read = read_permissions(&file, &folder)?;
            // The type last: once the permissions are goetia's, no other account can open the folder anew to make it a
            // link. One that has it open from before still can, while it is empty.
            (Some(read), file.metadata().map_err(type_unread)?)
        }
        // By name: where the folder may not be opened, the folder it is in still says what it is.
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            (None, std::fs::symlink_metadata(&folder).map_err(type_unread)?)
        }
        Err(e) => return Err(Error::os_at("read the permissions of", &folder, e)),
    };
    // A folder whose reparse tag is no link's (`link::is_name_surrogate`) is a directory to `is_dir`.
    let found = if !metadata.is_dir() {
        OwnFolderFound::NotAFolder
    } else {
        if let Some((actual, unknown)) = &read
            && unknown.is_empty()
            && is_as_wanted(actual, &expected)
        {
            return Ok(FolderOutcome::Present);
        }
        debug_assert_eq!(expected.owner, administrators(), "the command makes them the owner");
        // The command names the path as text, and Windows PowerShell takes no `\\?\` form.
        let path: Vec<u16> =
            display_path(&std::path::absolute(&folder).map_err(|e| Error::os_at("resolve", &folder, e))?)
                .as_os_str()
                .encode_wide()
                .collect();
        match read {
            Some((actual, unknown)) => OwnFolderFound::Folder {
                differences: differences(&actual, &unknown, &expected, account_name),
                remedy: match hold(program_data, own, (actual, unknown)) {
                    None => OwnFolderRemedy::TakeOver {
                        command: restoring_command(&path, &wanted.dacl_sddl()?),
                    },
                    Some(hold) => OwnFolderRemedy::MoveAside {
                        hold,
                        command: moving_aside_command(&path),
                    },
                },
            },
            None => OwnFolderFound::Unreadable {
                command: moving_aside_command(&path),
            },
        }
    };
    Err(Error::FolderNotAsMade {
        path: folder,
        found: Box::new(found),
    })
}

/// Why another account may have a hold on `own`, which is there and was read as `read`: something of its own in it, or it
/// open. The first reason found, or `None`. For `Goetia` that is also asked of the `logs` and `runs` in it: their own
/// refusals come after `Goetia`'s command, which changes what they inherit.
fn hold(program_data: &Path, own: OwnFolder, read: (ObjectSecurity, Vec<u8>)) -> Option<String> {
    match own {
        OwnFolder::Goetia => hold_on(read, ObjectKind::Folder).or_else(|| {
            [OwnFolder::Logs, OwnFolder::Runs]
                .into_iter()
                .find_map(|inside| hold_in_goetia(&inside.path(program_data)))
        }),
        OwnFolder::Logs | OwnFolder::Runs => hold_on(read, ObjectKind::TargetFolder),
    }
}

/// [`hold`] for `folder`, the `logs` or `runs` of a refused `Goetia`. One that is not there gives no reason, and one that
/// may not be read is a reason: an administrator can read those goetia made.
fn hold_in_goetia(folder: &Path) -> Option<String> {
    let error = match open_to_read_permissions(folder) {
        Ok(file) => match read_permissions(&file, folder) {
            Ok(read) => return hold_on(read, ObjectKind::TargetFolder),
            Err(e) => e.report().to_string(),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => e.to_string(),
    };
    Some(format!(
        "goetia could not read who can change {}: {error}",
        folder.display()
    ))
}

/// The first reason in a folder's own owner and permissions, judged as a `kind` ([`verdict`]).
fn hold_on((actual, unknown): (ObjectSecurity, Vec<u8>), kind: ObjectKind) -> Option<String> {
    let folder = ObjectSecurity { kind, ..actual };
    match verdict(std::slice::from_ref(&folder), None) {
        Err(Unsafe { path, account, right }) => {
            Some(format!("{} can {right} {}", account_name(&account), path.display()))
        }
        Ok(()) if !unknown.is_empty() => Some(format!(
            "{} has an entry of a kind goetia does not know",
            folder.path.display()
        )),
        Ok(()) => None,
    }
}

/// The folder `id` names, for the machine. `name` stands for it in an error.
pub(crate) fn known_folder(id: &GUID, name: &str) -> Result<PathBuf> {
    let mut path: *mut u16 = std::ptr::null_mut();
    // SAFETY: the folder ID is borrowed for the call; `KF_FLAG_DEFAULT` and no token ask for the
    // machine's folder; `path` is a valid out-pointer.
    let hresult = unsafe { SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut path) };
    let found = if hresult >= 0 {
        // SAFETY: on success `path` is a NUL-terminated string that is live until freed below.
        Ok(PathBuf::from(OsString::from_wide(unsafe { units_until_nul(path) })))
    } else {
        Err(locate_error(name, hresult))
    };
    // SAFETY: `path` is null or what `SHGetKnownFolderPath` allocated, which the caller frees
    // with `CoTaskMemFree` whether or not the call succeeded.
    unsafe { CoTaskMemFree(path.cast()) };
    found
}

/// The error for `SHGetKnownFolderPath` failing with `hresult`. A Win32 error wrapped as an
/// `HRESULT` is read as that error.
fn locate_error(name: &str, hresult: i32) -> Error {
    const FACILITY_WIN32: u32 = 0x8007_0000;
    let code = hresult as u32;
    let source = if code & 0xFFFF_0000 == FACILITY_WIN32 {
        io::Error::from_raw_os_error((code & 0xFFFF) as i32)
    } else {
        io::Error::other(format!("HRESULT {code:#010x}"))
    };
    Error::os(format!("locate {name}"), source)
}

#[cfg(test)]
#[path = "folder_tests.rs"]
mod folder_tests;
