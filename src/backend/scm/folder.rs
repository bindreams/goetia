//! The machine's well-known folders, as Windows names them. Their locations can be moved, so they
//! are asked for, never built from an environment variable a process may have changed.

use std::ffi::OsString;
use std::fs::Metadata;
use std::io;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramData, SHGetKnownFolderPath};
use windows_sys::core::GUID;

use super::shim::acl::{
    Descriptor, Judged, account_name, differences, display_path, file_owner, files_inherit_otherwise, is_as_wanted,
    is_trusted, is_unreadable, missing_components, open_unfollowed, read_permissions, require_acls_under,
    restoring_command,
};
use super::sid::administrators;
use super::wide::units_until_nul;
use crate::error::{Error, OwnFolderFound, Result};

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

/// `<program_data>\Goetia\runs`: what holds the run records of every task.
pub(crate) fn runs_folder(program_data: &Path) -> PathBuf {
    goetia_folder(program_data).join("runs")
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
/// it. A missing folder is made in the folder that judgement judged ([`Judged`]); one that appears while its parent is
/// judged is held to how it is made, and one that appears after that (as it is made) is refused, never adopted. One
/// that is there is held to how it is made before it is judged, so that one made otherwise (an older goetia's) is
/// refused as not as made, not for the rights it holds. Call it from every elevated write that registers a
/// shim.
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
    let metadata = file
        .metadata()
        .map_err(|e| Error::os_at("read the type of", folder, e))?;
    if !is_plain_directory(&metadata) || !is_trusted(&file_owner(&file, folder)?) {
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
    let judge = |path: &Path| judge_own(program_data, path, &judge);
    let goetia = goetia_folder(program_data);
    let found = judged(&goetia, &Descriptor::for_folder()?, &judge, making)?;
    if found == FolderOutcome::Absent || making == Making::Nothing {
        return Ok(found);
    }
    judged(&logs_folder(program_data), &Descriptor::for_logs()?, &judge, making)?;
    Ok(FolderOutcome::Present)
}

/// [`ensure_as_made`] of `folder`, which `judge` judges after, and which must sit on a volume that keeps permissions.
fn judged(
    folder: &Path,
    wanted: &Descriptor,
    judge: &impl Fn(&Path) -> Result<Judged>,
    making: Making,
) -> Result<FolderOutcome> {
    let outcome = ensure_as_made(folder, wanted, making, judge)?;
    judge(folder)?;
    Ok(outcome)
}

/// Makes `folder`, whose parent exists, with `wanted` when it is missing; one that is there must be as
/// `wanted` makes it (owner, protection and entries) or it is refused ([`Error::FolderNotAsMade`]). A folder
/// is never repaired or adopted, and one that appears after it was found missing is refused. A missing folder is
/// judged by `judge` first, which judges the folder it is made in, so that nothing is made under a folder that does
/// not pass, and it is made in that folder as judged ([`Judged`]); one that appears while it is judged is held to how
/// `wanted` makes it. Under [`Making::Nothing`] a folder that is missing is [`FolderOutcome::Absent`]: none is judged
/// or made.
pub(crate) fn ensure_as_made(
    folder: &Path,
    wanted: &Descriptor,
    making: Making,
    judge: &impl Fn(&Path) -> Result<Judged>,
) -> Result<FolderOutcome> {
    if missing_components(folder)?.is_empty() {
        return held_as_made(folder, wanted);
    }
    if making == Making::Nothing {
        return Ok(FolderOutcome::Absent);
    }
    let parent = judge(folder)?;
    require_acls_under(folder)?;
    let missing = missing_components(folder)?;
    if missing.is_empty() {
        return held_as_made(folder, wanted);
    }
    wanted.create_each(&missing, &parent)?;
    Ok(FolderOutcome::Present)
}

/// `judge`'s judgement of `path`, which is one of goetia's own folders under `program_data`. One of those folders that
/// it finds unsafe, or whose permissions it may not or cannot read, was changed since it was held to how goetia makes
/// it, and is refused as one that is not as made. An access denied at a folder may come from the one it is in, so
/// that one is held first.
pub(crate) fn judge_own(program_data: &Path, path: &Path, judge: &impl Fn(&Path) -> Result<Judged>) -> Result<Judged> {
    judge(path).or_else(|e| {
        let refused = match &e {
            Error::FolderUnsafe { path, .. } => Some(path),
            Error::Os { path: Some(path), .. } if is_denied(&e) || is_unreadable(&e) => Some(path),
            _ => None,
        };
        if let Some(refused) = refused.map(|path| display_path(path)) {
            for (folder, wanted) in own_folders(program_data)? {
                if refused.starts_with(display_path(&folder)) {
                    held_as_made(&folder, &wanted)?;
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

/// Goetia's own folders under `program_data`, with what makes each, a folder before those in it.
fn own_folders(program_data: &Path) -> Result<[(PathBuf, Descriptor); 3]> {
    Ok([
        (goetia_folder(program_data), Descriptor::for_folder()?),
        (logs_folder(program_data), Descriptor::for_logs()?),
        (runs_folder(program_data), Descriptor::for_folder()?),
    ])
}

/// `Present` when `folder`, which is there, is as `wanted` makes it (owner, protection and entries), and
/// [`Error::FolderNotAsMade`] when it is not, or when its owner and permissions may not be read (access denied). Reads
/// only.
fn held_as_made(folder: &Path, wanted: &Descriptor) -> Result<FolderOutcome> {
    let expected = wanted.wanted()?;
    let holds_logs = is_logs_folder(folder);
    let found = match read_permissions(folder) {
        Ok((actual, unknown)) if unknown.is_empty() && is_as_wanted(&actual, &expected) => {
            return Ok(FolderOutcome::Present);
        }
        Ok((actual, unknown)) => Some((
            differences(&actual, &unknown, &expected, account_name),
            holds_logs && files_inherit_otherwise(&actual, &expected),
        )),
        Err(e) if is_denied(&e) => None,
        Err(e) => return Err(e),
    };
    // By name: where the folder may not be opened, the folder it is in still says what it is.
    let metadata = std::fs::symlink_metadata(folder).map_err(|e| Error::os_at("read the type of", folder, e))?;
    let found = if is_plain_directory(&metadata) {
        debug_assert_eq!(expected.owner, administrators(), "the command makes them the owner");
        // The command names the path as text, and Windows PowerShell takes no `\\?\` form.
        let path: Vec<u16> =
            display_path(&std::path::absolute(folder).map_err(|e| Error::os_at("resolve", folder, e))?)
                .as_os_str()
                .encode_wide()
                .collect();
        let command = restoring_command(&path, &wanted.dacl_sddl()?);
        match found {
            Some((differences, takes_log_access)) => OwnFolderFound::Folder {
                differences,
                command,
                takes_log_access,
            },
            // What the logs inherit cannot be told, so it may be an older goetia's.
            None => OwnFolderFound::Unreadable {
                command,
                takes_log_access: holds_logs,
            },
        }
    } else {
        OwnFolderFound::NotAFolder
    };
    Err(Error::FolderNotAsMade {
        path: folder.to_path_buf(),
        found: Box::new(found),
    })
}

/// Whether `folder`, one of goetia's own, is the [`logs_folder`].
fn is_logs_folder(folder: &Path) -> bool {
    let program_data = folder.parent().and_then(Path::parent);
    program_data.is_some_and(|program_data| logs_folder(program_data) == folder)
}

/// Whether `metadata`, read without following a link, is of a directory that is no link or other reparse point.
fn is_plain_directory(metadata: &Metadata) -> bool {
    metadata.file_attributes() & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == FILE_ATTRIBUTE_DIRECTORY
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
