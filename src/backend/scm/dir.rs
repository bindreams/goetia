//! A directory as one handle that never follows a link, and everything done to what is in it through that
//! handle: a task's records directory, and the folder goetia makes a folder in ([`ParentDir`]). The exception is the
//! folder the first folder of a path is made in, opened following links and held to where the permission check
//! judged they lead; with nothing judged, wherever they lead ([`ParentDir::open_judged`]).
//!
//! **The threat.** The account a task runs as holds `ADD_FILE` on its own empty directory, which is all it
//! takes to make it a mount point to any folder (measured on windows-2022 and windows-2025); no permission
//! closes that, since an account that writes records needs the right (`Descriptor::for_runs`). What the
//! elevated side does to the directory is therefore done through one handle, opened without following a
//! link and refused when it shows one ([`Dir::open`]), or through one opened from that handle ([`open_again`]); a
//! removal alone takes a link and deletes it ([`Dir::open_even_if_link`]).
//!
//! Measured: a handle held while the account makes the directory a mount point stays on the directory
//! itself. Its listing is empty and every open relative to it, a create too, fails with
//! `STATUS_REPARSE_POINT_NOT_RESOLVED`, so nothing reaches the target; [`Dir::open_error`] reads that status as a
//! link at a task's records directory, and [`ParentDir::create`] as one at the folder it makes in, except on a
//! directory nothing judged ([`Judged::Unjudged`]), where it stays Windows' error (`ERROR_CANT_RESOLVE_FILENAME`,
//! 1921). Every child is opened relative to the handle by its bare name ([`Dir::open_in`]), which does not follow a
//! link either. There is no operation on a child by its path.
//!
//! The handle is opened without `DELETE`: one with it stopped the account's rename of a record on
//! windows-2022. The directory is deleted through a second handle opened relative to its parent
//! ([`Dir::remove`]).

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::{null, null_mut};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile, RtlDosPathNameToNtPathName_U_WithStatus,
};
use windows_sys::Win32::Foundation::{
    ERROR_NO_MORE_FILES, HANDLE, NO_ERROR, NTSTATUS, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError,
    STATUS_OBJECT_NAME_INVALID, STATUS_REPARSE_POINT_NOT_RESOLVED, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_DIRECTORY, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_BOTH_DIR_INFO, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_DISK,
    FILE_TYPE_UNKNOWN, FileDispositionInfoEx, FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo,
    GetFileInformationByHandleEx, GetFileType, GetFinalPathNameByHandleW, READ_CONTROL, SYNCHRONIZE,
    SetFileInformationByHandle, WRITE_DAC,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::WindowsProgramming::RtlFreeUnicodeString;

use crate::backend::scm::link::is_link;
use crate::backend::scm::shim::acl::{Descriptor, Judged, display_path, file_id};
use crate::backend::scm::wide::wide_null;
use crate::error::{Error, OwnFolderKind};

/// What every handle `Dir` opens shares: all of it. A holder that shared less would make
/// another party's open, the account's or the removal's, a sharing violation of its own.
pub(in crate::backend::scm) const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// What the handle on the directory is opened for: to list it, to make files in it and to open its
/// entries. Deleting an entry needs no more of it (`runs::files::delete`), and the
/// directory itself is deleted through another handle (see the module's note).
const ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_ADD_FILE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;

/// What the handle on a directory goetia makes a folder in is opened for when it follows links: the right to add a
/// folder, which the create needs of the directory anyway. The create is checked against the directory's permissions
/// for the caller, not against the handle, and the final path is read with this alone; an open for no access is
/// refused (all measured). So a directory that grants only that right is enough.
const MAKE_IN: u32 = FILE_ADD_SUBDIRECTORY;

/// The option of an [`open_in`](Dir::open_in) whose handle is read or written with `ReadFile` or
/// `WriteFile`, which need it a synchronous handle; the access must then include `SYNCHRONIZE`. A handle
/// for a delete, a rename or a query has neither: see [`Dir::open_in`].
pub(super) const SYNCHRONOUS_IO: u32 = FILE_SYNCHRONOUS_IO_NONALERT;

/// Whether `name` is a bare name and no path, which is all a handle on a directory opens or renames to.
pub(super) fn is_bare(name: &OsStr) -> bool {
    name.encode_wide().all(|unit| unit != u16::from(b'\\'))
}

/// One entry of a directory's listing.
pub(super) struct Listed {
    pub name: OsString,
    /// A directory, or a link to one (a junction, a directory symlink): [`Dir::from_open`] tells which, on
    /// a handle opened without following a link.
    pub directory: bool,
}

/// A directory open for the elevated side's work on it, or for the account's own writes.
pub(in crate::backend::scm) struct Dir {
    file: File,
    path: PathBuf,
    link: bool,
}

impl Dir {
    /// Opens the directory `path` without following a link at it, and refuses one: a link where goetia made
    /// a directory is not goetia's ([`ErrorKind::NotADirectory`](io::ErrorKind::NotADirectory)). A directory
    /// that is not there is [`NotFound`](io::ErrorKind::NotFound).
    pub(in crate::backend::scm) fn open(path: &Path) -> io::Result<Dir> {
        Self::open_with(path, ACCESS)?.not_a_link()
    }

    /// Opens a task's records directory for [`Descriptor::apply_to`] and nothing else: the handle can read and change
    /// its permissions and tell a link, not list it or open what is in it. A link is [`Error::RecordsDirLink`].
    pub(super) fn open_for_dacl(path: &Path) -> crate::error::Result<Dir> {
        let access = READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES;
        let dir = Self::open_with(path, access).map_err(|e| Error::os_at("open", path, e))?;
        if dir.link {
            return Err(dir.link_refusal());
        }
        Ok(dir)
    }

    /// Opens `path`, which may be a link: the handle is on the link itself ([`Dir::is_link`]), never on what
    /// it points to. For the removal, which deletes a link, and for asking whether there is anything.
    pub(super) fn open_even_if_link(path: &Path) -> io::Result<Dir> {
        Self::open_with(path, ACCESS)
    }

    /// Opens the directory `path`, following links, for [`open_in`](Dir::open_in) alone. Asked for as a directory, so
    /// that a pipe at `path` is not opened; the directory of a device that has one (the pipes' own) is refused.
    pub(super) fn open_followed(path: &Path) -> io::Result<Dir> {
        let file = open_directory(path, FILE_READ_ATTRIBUTES)?;
        require_file_system(&file, path)?;
        Ok(Dir {
            file,
            path: path.to_path_buf(),
            link: false,
        })
    }

    fn open_with(path: &Path, access: u32) -> io::Result<Dir> {
        let file = OpenOptions::new()
            .access_mode(access)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let link = is_link(&file)?;
        Ok(Dir {
            file,
            path: path.to_path_buf(),
            link,
        })
    }

    /// `file`, which was opened without following a link, as the records directory at `path`. It is a link when it
    /// has a reparse point whose tag is a name surrogate ([`is_link`]); a directory with any other tag is
    /// data goetia has no reason to refuse.
    pub(super) fn from_open(file: File, path: PathBuf) -> io::Result<Dir> {
        let link = is_link(&file)?;
        Ok(Dir { file, path, link })
    }

    fn not_a_link(self) -> io::Result<Dir> {
        if self.link {
            return Err(self.link_error());
        }
        Ok(self)
    }

    /// The refusal of this directory, as a task's records directory, that is a link where goetia made a directory: for
    /// a caller that reports a goetia error. A `Dir` of `runs` (`Runs::has_directory`, the marker's delete) and
    /// [`Dir::remove`]'s parent, also `runs`, refuse a link in these words too; they need [`Dir::own_link_refusal`]
    /// (filed after the line).
    pub(in crate::backend::scm) fn link_refusal(&self) -> Error {
        Error::RecordsDirLink {
            path: self.path.clone(),
        }
    }

    /// The refusal of this directory, goetia's own folder of `kind`, that is a link ([`Error::OwnFolderLink`]).
    pub(in crate::backend::scm) fn own_link_refusal(&self, kind: OwnFolderKind) -> Error {
        Error::OwnFolderLink {
            path: self.path.clone(),
            kind,
        }
    }

    /// [`Dir::link_refusal`] as [`NotADirectory`](io::ErrorKind::NotADirectory), for the operations on the records
    /// that report an I/O error.
    pub(super) fn link_error(&self) -> io::Error {
        io::Error::new(io::ErrorKind::NotADirectory, self.link_refusal())
    }

    /// The error of an [`open_in`](Dir::open_in) that failed with `status`: a directory that became a link
    /// since it was opened is a link ([`Dir::open`]), and anything else is what Windows calls it.
    pub(super) fn open_error(&self, status: NTSTATUS) -> io::Error {
        if status == STATUS_REPARSE_POINT_NOT_RESOLVED {
            self.link_error()
        } else {
            io_error(status)
        }
    }

    /// Whether the directory is a link (a mount point or a symlink) and not a directory of its own.
    pub(super) fn is_link(&self) -> bool {
        self.link
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// The handle, for the one call that takes it: the write of the directory's owner and permissions, which needs a
    /// directory opened by [`Dir::open_for_dacl`].
    pub(super) fn file(&self) -> &File {
        &self.file
    }

    /// What the directory lists, through its own handle, in no order. Names are the file system's, as
    /// UTF-16 and not necessarily Unicode.
    pub(super) fn list(&self) -> io::Result<Vec<Listed>> {
        let mut listed = Vec::new();
        let mut buffer = vec![0u64; 8192];
        let mut class = FileIdBothDirectoryRestartInfo;
        loop {
            // SAFETY: `buffer` is writable for the length given; the handle is live and was opened to list.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    self.file.as_raw_handle() as HANDLE,
                    class,
                    buffer.as_mut_ptr().cast(),
                    (buffer.len() * size_of::<u64>()) as u32,
                )
            };
            class = FileIdBothDirectoryInfo;
            if ok == 0 {
                let e = io::Error::last_os_error();
                return if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    Ok(listed)
                } else {
                    Err(e)
                };
            }
            let base = buffer.as_ptr().cast::<u8>();
            let mut offset = 0usize;
            loop {
                // SAFETY: the call filled `buffer` with entries chained by `NextEntryOffset`, each at an
                // 8-byte offset from the start; the name is `FileNameLength` bytes at `FileName`.
                let (info, name) = unsafe {
                    let info = &*base.add(offset).cast::<FILE_ID_BOTH_DIR_INFO>();
                    let units = std::slice::from_raw_parts(info.FileName.as_ptr(), info.FileNameLength as usize / 2);
                    (info, OsString::from_wide(units))
                };
                if name != "." && name != ".." {
                    listed.push(Listed {
                        name,
                        directory: info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
                    });
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                offset += info.NextEntryOffset as usize;
            }
        }
    }

    /// Opens or creates the entry `name` of the directory, relative to its handle. **It never follows a
    /// link** (`FILE_OPEN_REPARSE_POINT`). `access` is what the handle is for, `share` what it lets others
    /// do, `disposition` is one of `FILE_OPEN`, `FILE_CREATE` and `FILE_OPEN_IF`, and `options` is more
    /// `NtCreateFile` options (`FILE_NON_DIRECTORY_FILE`, say). An entry it creates has `descriptor`'s owner and
    /// permissions from the start; with `None`, what the directory gives it.
    ///
    /// Nothing is added to `access`: a handle that is read or written asks for `SYNCHRONIZE` and passes
    /// [`SYNCHRONOUS_IO`]; one for a delete, a rename or a query has neither
    /// (`runs::files::delete`). The error is the `NTSTATUS`, which tells a pending delete
    /// from a refusal where the Win32 code does not; [`Dir::open_error`] words it, and [`ParentDir::create`] its own.
    pub(in crate::backend::scm) fn open_in(
        &self,
        name: &OsStr,
        access: u32,
        share: u32,
        disposition: u32,
        options: u32,
        descriptor: Option<&Descriptor>,
    ) -> Result<File, NTSTATUS> {
        debug_assert!(is_bare(name), "a name, not a path");
        // An interior NUL is refused as `wide_null` does everywhere goetia sends text; a counted string has
        // no terminator to keep.
        let mut units = wide_null(name).map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
        units.pop();
        let bytes = u16::try_from(units.len() * size_of::<u16>()).map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
        let name = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: units.as_mut_ptr(),
        };
        nt_create(
            self.file.as_raw_handle() as HANDLE,
            &name,
            access,
            share,
            disposition,
            options | FILE_OPEN_REPARSE_POINT,
            descriptor,
        )
    }

    /// Deletes the directory, which must be empty, or a link, which is deleted itself. It is done through a
    /// second handle, opened relative to the parent for `DELETE` and matched to this one by its file ID, so
    /// that this handle needs no `DELETE`. A directory another handle holds without sharing delete is a
    /// sharing violation, and one that is not empty is [`DirectoryNotEmpty`](io::ErrorKind::DirectoryNotEmpty).
    pub(super) fn remove(&self) -> io::Result<()> {
        let (Some(parent), Some(name)) = (self.path.parent(), self.path.file_name()) else {
            return Err(io::Error::other(format!(
                "{} has no parent to delete it from",
                self.path.display()
            )));
        };
        let parent = Dir::open(parent)?;
        let second = parent
            .open_in(name, DELETE | FILE_READ_ATTRIBUTES, SHARE_ALL, FILE_OPEN, 0, None)
            .map_err(|status| parent.open_error(status))?;
        if file_id(&second)? != file_id(&self.file)? {
            return Err(io::Error::other(format!(
                "{} was replaced while goetia had it open",
                self.path.display()
            )));
        }
        delete_by_disposition(&second)
    }
}

/// A directory held to make folders in, relative to its handle ([`ParentDir::create`]), and what it was opened as,
/// which says what a link found there is.
pub(in crate::backend::scm) struct ParentDir {
    dir: Dir,
    opened: Opened,
}

/// What a [`ParentDir`] was opened as.
enum Opened {
    /// A folder goetia made, of this kind: a link there is not goetia's ([`Error::OwnFolderLink`]).
    Own(OwnFolderKind),
    /// The folder the permission check judged at this final path: one that is not, or that became a link, is refused
    /// ([`Error::FolderNotAsJudged`]).
    Judged(PathBuf),
    /// A folder nothing judged ([`Judged::Unjudged`]): the caller vouches for it, and one that became a link while
    /// held is told in Windows' words.
    Unjudged,
}

impl ParentDir {
    /// Opens the directory `path`, following links. One the permission check judged [`At`](Judged::At) a final path
    /// must be the directory there, so one that became a link or leads elsewhere since is
    /// [`Error::FolderNotAsJudged`]. One [`Unjudged`](Judged::Unjudged) is the directory its path leads to, links
    /// included. The handle asks for [`MAKE_IN`] alone.
    pub(in crate::backend::scm) fn open_judged(path: &Path, judged: &Judged) -> crate::error::Result<ParentDir> {
        let file = open_directory(path, MAKE_IN).map_err(|e| Error::os_at("open", path, e))?;
        let opened = match judged {
            Judged::At(at) => {
                let final_at = final_path(&file).map_err(|e| Error::os_at("read the final path of", path, e))?;
                if final_at != *at {
                    return Err(Error::FolderNotAsJudged {
                        path: path.to_path_buf(),
                        judged: display_path(at),
                    });
                }
                Opened::Judged(at.clone())
            }
            Judged::Unjudged => Opened::Unjudged,
        };
        let dir = Dir {
            file,
            path: path.to_path_buf(),
            link: false,
        };
        Ok(ParentDir { dir, opened })
    }

    /// Opens the directory `path`, a folder goetia made of `kind`, without following a link, and refuses one
    /// ([`Error::OwnFolderLink`]). The handle asks only to read the attributes, which tell a link.
    pub(in crate::backend::scm) fn open_own(path: &Path, kind: OwnFolderKind) -> crate::error::Result<ParentDir> {
        let dir = Dir::open_with(path, FILE_READ_ATTRIBUTES).map_err(|e| Error::os_at("open", path, e))?;
        if dir.is_link() {
            return Err(dir.own_link_refusal(kind));
        }
        Ok(ParentDir {
            dir,
            opened: Opened::Own(kind),
        })
    }

    /// Opens the file or folder `name` in this directory, relative to its handle, as [`open_to_read_permissions`] opens a
    /// path. The error is Windows', also where this directory became a link while held.
    pub(in crate::backend::scm) fn open_to_read_permissions(&self, name: &OsStr) -> io::Result<File> {
        let (access, options) = TO_READ_PERMISSIONS;
        self.dir
            .open_in(name, access, SHARE_ALL, FILE_OPEN, options, None)
            .map_err(io_error)
    }

    /// Creates the folder `name` in this directory, relative to its handle, with `descriptor`'s owner and permissions
    /// from the start. Its errors are [`ParentDir::create_error`]'s.
    pub(in crate::backend::scm) fn create(&self, name: &OsStr, descriptor: &Descriptor) -> crate::error::Result<()> {
        self.dir
            .open_in(
                name,
                FILE_READ_ATTRIBUTES,
                SHARE_ALL,
                FILE_CREATE,
                FILE_DIRECTORY_FILE,
                Some(descriptor),
            )
            .map(drop)
            .map_err(|status| self.create_error(name, status))
    }

    /// The error of the create of the folder `name` in this directory that failed with `status`. One that exists is
    /// [`Error::AlreadyExists`]. A directory that became a link while held is refused as [`ParentDir::open_own`] and
    /// [`ParentDir::open_judged`] refuse one, except one nothing judged, whose error is Windows'. Anything else is
    /// what Windows calls it.
    fn create_error(&self, name: &OsStr, status: NTSTATUS) -> Error {
        let made = self.dir.path.join(name);
        let path = self.dir.path.clone();
        match &self.opened {
            Opened::Own(kind) if status == STATUS_REPARSE_POINT_NOT_RESOLVED => {
                return Error::OwnFolderLink { path, kind: *kind };
            }
            Opened::Judged(at) if status == STATUS_REPARSE_POINT_NOT_RESOLVED => {
                return Error::FolderNotAsJudged {
                    path,
                    judged: display_path(at),
                };
            }
            Opened::Own(_) | Opened::Judged(_) | Opened::Unjudged => {}
        }
        let e = io_error(status);
        if e.kind() == io::ErrorKind::AlreadyExists {
            return Error::AlreadyExists { path: made };
        }
        Error::os_at("create", made, e)
    }
}

/// Refuses `file`, open on the directory `path`, unless a file system has it.
fn require_file_system(file: &File, path: &Path) -> io::Result<()> {
    // SAFETY: a live handle.
    let kind = unsafe { GetFileType(file.as_raw_handle() as HANDLE) };
    if kind == FILE_TYPE_UNKNOWN {
        // Also what a failed query answers. One that did not fail leaves `NO_ERROR`.
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(NO_ERROR as i32) {
            return Err(e);
        }
    }
    if kind != FILE_TYPE_DISK {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{} is not a folder of a file system", path.display()),
        ));
    }
    Ok(())
}

/// Opens the directory `path`, following links, for `access` alone, shared for everything. A file is `NotADirectory`,
/// in Windows' words.
fn open_directory(path: &Path, access: u32) -> io::Result<File> {
    open_for_alone(path, access, FILE_DIRECTORY_FILE)
}

/// The access and the `NtCreateFile` options of an open that reads an object's owner, permissions and type.
///
/// The right to read the type (`FILE_READ_ATTRIBUTES`) refuses nothing that could be told without it: Windows grants it
/// to whoever may list the folder the object is in, which reading the type by name takes too. With backup intent, a
/// caller that has the backup privilege enabled reads them whatever they are.
const TO_READ_PERMISSIONS: (u32, u32) = (
    READ_CONTROL | FILE_READ_ATTRIBUTES,
    FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT,
);

/// Opens the file or folder `path` to read its owner, its permissions and its type and nothing else of it, shared for
/// everything ([`TO_READ_PERMISSIONS`]). A link is opened as itself, not followed.
pub(in crate::backend::scm) fn open_to_read_permissions(path: &Path) -> io::Result<File> {
    let (access, options) = TO_READ_PERMISSIONS;
    open_for_alone(&verbatim(path)?, access, options)
}

/// Opens the folder `path` for `SYNCHRONIZE` alone, shared for everything, not following a link: denied where this
/// account may not rename the folder although it may delete it from the folder it is in, which gives a rename every other
/// right it asks for. Backup intent is not asked for, as the rename goes by the permissions.
pub(in crate::backend::scm) fn open_to_synchronize(path: &Path) -> io::Result<File> {
    open_for_alone(&verbatim(path)?, SYNCHRONIZE, FILE_OPEN_REPARSE_POINT)
}

/// `path` as a verbatim one (`\\?\C:\..`), which is not held to `MAX_PATH`. A device's path (`\\.\..`) is kept.
fn verbatim(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let Some(Component::Prefix(prefix)) = absolute.components().next() else {
        return Ok(absolute);
    };
    let (start, rest) = match prefix.kind() {
        Prefix::Disk(_) => (r"\\?\", absolute.as_os_str().encode_wide().collect::<Vec<u16>>()),
        // `\\server\share\..`, from its second backslash.
        Prefix::UNC(..) => (r"\\?\UNC", absolute.as_os_str().encode_wide().skip(1).collect()),
        _ => return Ok(absolute),
    };
    let units: Vec<u16> = start.encode_utf16().chain(rest).collect();
    Ok(PathBuf::from(OsString::from_wide(&units)))
}

/// Opens `path` for `access` alone with the `NtCreateFile` options `options`, shared for everything. `NtCreateFile` and
/// not `CreateFileW`, which adds `SYNCHRONIZE` and `FILE_READ_ATTRIBUTES` to what is asked, so that what does not grant
/// them opens.
fn open_for_alone(path: &Path, access: u32, options: u32) -> io::Result<File> {
    let wide = wide_null(path)?;
    let mut name = NtPath(UNICODE_STRING {
        Length: 0,
        MaximumLength: 0,
        Buffer: null_mut(),
    });
    // SAFETY: `wide` is NUL-terminated; `name.0` is a valid out-pointer, which the call fills with a buffer `NtPath`
    // frees; no file part is asked for.
    let status = unsafe { RtlDosPathNameToNtPathName_U_WithStatus(wide.as_ptr(), &mut name.0, null_mut(), null()) };
    if status < 0 {
        return Err(io_error(status));
    }
    nt_create(null_mut(), &name.0, access, SHARE_ALL, FILE_OPEN, options, None).map_err(io_error)
}

/// Opens the file or folder that `file` is open on again, for `access` alone, shared for everything: the same object,
/// wherever its path leads by now. `NtCreateFile` and not `ReOpenFile`, which is access denied for a folder (measured).
pub(in crate::backend::scm) fn open_again(file: &File, access: u32) -> io::Result<File> {
    // An empty name, relative to a handle, is what the handle is open on.
    let name = UNICODE_STRING {
        Length: 0,
        MaximumLength: 0,
        Buffer: null_mut(),
    };
    nt_create(
        file.as_raw_handle() as HANDLE,
        &name,
        access,
        SHARE_ALL,
        FILE_OPEN,
        FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT,
        None,
    )
    .map_err(io_error)
}

/// A path in the form `NtCreateFile` takes, as `RtlDosPathNameToNtPathName_U_WithStatus` allocated it, freed on drop.
struct NtPath(UNICODE_STRING);

impl Drop for NtPath {
    fn drop(&mut self) {
        // SAFETY: the buffer is null or the one the conversion allocated, and is freed once.
        unsafe { RtlFreeUnicodeString(&mut self.0) };
    }
}

/// `NtCreateFile` of `name`, relative to what `root` is open on or, when it is null, a full NT path. See
/// [`Dir::open_in`] for the rest; nothing is added to `options`.
fn nt_create(
    root: HANDLE,
    name: &UNICODE_STRING,
    access: u32,
    share: u32,
    disposition: u32,
    options: u32,
    descriptor: Option<&Descriptor>,
) -> Result<File, NTSTATUS> {
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: root,
        ObjectName: name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: descriptor.map_or(null(), |descriptor| {
            descriptor.attributes().lpSecurityDescriptor.cast_const().cast()
        }),
        SecurityQualityOfService: null(),
    };
    let mut handle: HANDLE = null_mut();
    let mut block = IO_STATUS_BLOCK::default();
    // SAFETY: `attributes`, the name and the descriptor it points at and the handle it is relative to outlive the
    // call; `handle` and `block` are valid out-pointers.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access,
            &attributes,
            &mut block,
            null(),
            0,
            share,
            disposition,
            options,
            null(),
            0,
        )
    };
    if status < 0 {
        return Err(status);
    }
    // SAFETY: `handle` was just opened and nothing else owns it.
    Ok(unsafe { File::from_raw_handle(handle.cast()) })
}

/// The final path of what `file` is open on, as `std::fs::canonicalize` gives it (normalized, with the drive letter:
/// `\\?\C:\..`), so that the two compare equal for one directory.
fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; 512];
    loop {
        let capacity = u32::try_from(buffer.len()).map_err(|_| io::Error::other("a final path too long to read"))?;
        // SAFETY: `file` is a live handle; `buffer` is writable for `capacity` units.
        let length =
            unsafe { GetFinalPathNameByHandleW(file.as_raw_handle() as HANDLE, buffer.as_mut_ptr(), capacity, 0) };
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        // A buffer too small is answered with the size it needs, the NUL included.
        if length < capacity {
            buffer.truncate(length as usize);
            return Ok(PathBuf::from(OsString::from_wide(&buffer)));
        }
        buffer.resize(length as usize, 0);
    }
}

/// The error an `NTSTATUS` is, as the Win32 call that would have returned it reports it.
pub(super) fn io_error(status: NTSTATUS) -> io::Error {
    // SAFETY: a pure conversion of a number.
    let code = unsafe { RtlNtStatusToDosError(status) };
    io::Error::from_raw_os_error(code as i32)
}

/// Deletes the file or directory `file` is open on, with POSIX semantics: its name goes at once, whoever
/// else has it open and shares delete (measured), and a READONLY file goes too. `file` must have been opened
/// with `DELETE`.
pub(super) fn delete_by_disposition(file: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    // SAFETY: `file` is a live handle; `info` is `size_of::<FILE_DISPOSITION_INFO_EX>()` readable bytes.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileDispositionInfoEx,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
#[path = "dir_tests.rs"]
pub(in crate::backend::scm) mod dir_tests;
