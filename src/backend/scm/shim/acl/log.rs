//! Judges a daemon's own `logs:` path at install; the shim opens it as the daemon's account and refuses a link at
//! its name. The log's folder is the one the name is looked up in after links are followed; it is judged strictly
//! ([`ObjectKind::LogFolder`]), every folder above it as any folder and every link on the way as one that nobody else
//! may retarget ([`ObjectKind::Link`]). A log that exists is judged by its own
//! permissions and refused if it is a link or has more than one name; one that does not is judged by what it would
//! inherit ([`inherited_file`]). A missing folder is refused, and so is a name with a stream in it.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, READ_CONTROL,
};

use super::*;
use crate::backend::scm::link::{is_link, standard_info};
use crate::backend::scm::manager::identity;
use crate::backend::scm::sid::creator_owner;
use crate::error::{FolderFirst, LogRefusal, log_folder_command};
use crate::spec::Id;

/// `OBJECT_INHERIT_ACE`: the entry is passed on to the files made in the folder it is on.
const OBJECT_INHERIT_ACE: u8 = 0x01;

/// Judges `log`, the `logs:` path of the daemon `id`, which runs as `daemon`, whatever a manager's
/// [`CheckPermissions`] is: no caller vouches for a path the user names. A refusal for the permissions of a folder
/// on the way, of the log's own folder or of the log is [`Error::FolderUnsafe`] for a daemon's log, naming what was
/// refused ([`LogRefusal`]); one for what the path is or where is [`Error::Invalid`]. Nothing is made. The refusal
/// names the daemon's account by its SID's name, or by `given_name` (the install's) when the SID has none yet (a
/// virtual account before its service exists).
pub(crate) fn check_log(id: &Id, log: &Path, daemon: &Sid, given_name: &str) -> Result<()> {
    let refuse = |message: String| Error::Invalid {
        daemon: id.to_string(),
        message,
        source: None,
    };
    let absolute = std::path::absolute(log).map_err(|e| Error::os_at("make absolute", log, e))?;
    let (Some(folder), Some(name)) = (absolute.parent(), absolute.file_name()) else {
        return Err(refuse(format!("`logs: {}` does not name a file", log.display())));
    };
    // A stream is opened through the entry it belongs to, which is what the check would have to judge.
    if name.encode_wide().any(|unit| unit == u16::from(b':')) {
        return Err(refuse(format!(
            "`logs: {}` names a stream of a file (after its `:`), and a stream is not allowed; name the file alone",
            log.display()
        )));
    }
    let daemon_name = identity::account_name_of_sid(daemon).unwrap_or_else(|_| given_name.to_string());
    let daemon_sid = sid_display(daemon);

    let not_a_folder = |object: &Path| {
        refuse(format!(
            "`logs: {}` is in {}, which is not a folder",
            log.display(),
            display_path(object).display()
        ))
    };
    let final_folder = match fs::canonicalize(folder) {
        Ok(final_folder) => final_folder,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(match missing(folder)? {
                Missing::Folders(missing) => {
                    let commands: String = missing
                        .iter()
                        .map(|made| {
                            format!(
                                ", then `{}`",
                                log_folder_command(&display_path(made), None, &daemon_sid)
                            )
                        })
                        .collect();
                    refuse(format!(
                        "`logs: {}` is in a folder that does not exist ({}), and the shim does not make it; make it, \
                         and each missing folder above it, so that only administrators and {daemon_name} can change \
                         them (a folder made takes what its parent passes on, and each is judged): in an elevated \
                         prompt run `mkdir \"{}\"`{commands}; or remove `logs:` to use goetia's own log",
                        log.display(),
                        display_path(missing[0]).display(),
                        display_path(folder).display(),
                    ))
                }
                Missing::DanglingLink(link) => refuse(format!(
                    "`logs: {}` is in a folder that does not exist: {} is a link that leads to nothing, and the shim \
                     makes no folder; remove the link or name another `logs:` path, or remove `logs:` to use goetia's \
                     own log",
                    log.display(),
                    display_path(link).display()
                )),
                Missing::Root(root) => refuse(format!(
                    "`logs: {}` is on {}, a drive or share that is not there; name a `logs:` path on one that is, or \
                     remove `logs:` to use goetia's own log",
                    log.display(),
                    display_path(root).display()
                )),
                Missing::NotAFolder(object) => not_a_folder(object),
            });
        }
        Err(e) => return Err(Error::os_at("resolve", folder, e)),
    };
    let shown_folder = display_path(&final_folder);
    let as_log = |refused: LogRefusal| FolderRole::DaemonLog {
        folder: shown_folder.clone(),
        daemon: daemon_name.clone(),
        daemon_sid: daemon_sid.clone(),
        refused,
    };
    // The reads refuse a volume that keeps no permissions in the words for the shim's own folders.
    let on_volume = |e: Error| match e {
        Error::FolderUnsafe {
            path, account, right, ..
        } if right == BYPASS_ACCESS_CONTROL_ON => Error::FolderUnsafe {
            path,
            account,
            right,
            role: Box::new(as_log(LogRefusal::Volume)),
        },
        other => other,
    };

    let mut own = read_path(&final_folder).map_err(on_volume)?;
    if own.kind != ObjectKind::Folder {
        return Err(not_a_folder(&final_folder));
    }
    let made = inherited_file(&own, daemon, shown_folder.join(name));
    let made_at = made.path.clone();
    // What a log that is there holds once `/reset` gives it what its folder passes on; its owner stays.
    let mut reset = made.clone();
    own.kind = ObjectKind::LogFolder;
    let mut chain = system::read_chain(folder).map_err(on_volume)?;
    chain.insert(0, own);

    let existing = match open_as_itself(&absolute)? {
        None => {
            chain.push(made);
            None
        }
        Some(file) => {
            let info = standard_info(&file).map_err(|e| Error::os_at("read", &absolute, e))?;
            if is_link(&file).map_err(|e| Error::os_at("read the type of", &absolute, e))? {
                return Err(refuse(format!(
                    "`logs: {}` is a link, which the daemon's log does not follow; remove it, or name the file the \
                     log is to be in",
                    log.display()
                )));
            }
            if info.Directory {
                return Err(refuse(format!(
                    "`logs: {}` is a folder; name the file the log is to be in",
                    log.display()
                )));
            }
            if info.NumberOfLinks > 1 {
                return Err(refuse(format!(
                    "`logs: {}` has more than one name (a hard link), so appending to it may change a file that is \
                     somewhere else; delete the extra names, or name another file",
                    log.display()
                )));
            }
            let shown = display_path(&absolute);
            let held = read_object(&file, shown.clone())?;
            reset.owner = held.owner.clone();
            chain.push(held);
            Some(shown)
        }
    };

    verdict(&chain, Some(daemon)).map_err(|refusal| {
        let path = refusal.path.clone();
        let account_sid = sid_display(&refusal.account);
        let refused = if existing.as_ref() == Some(&path) {
            if refusal.right == OWN {
                LogRefusal::Owner { object: path }
            } else {
                LogRefusal::LogEntry {
                    log: path,
                    folder_first: match verdict(std::slice::from_ref(&reset), Some(daemon)) {
                        Err(passed) => FolderFirst::Remove {
                            account_sid: sid_display(&passed.account),
                        },
                        Ok(()) if granted_to(&reset, daemon) & DEFAULT_LOG_ACCESS != DEFAULT_LOG_ACCESS => {
                            FolderFirst::Grant
                        }
                        Ok(()) => FolderFirst::Nothing,
                    },
                }
            }
        } else if path == shown_folder && refusal.right == OWN {
            LogRefusal::Owner { object: path }
        } else if path == shown_folder || path == made_at {
            // The log the shim would make holds what its folder passes on: the folder is what to fix.
            LogRefusal::FolderEntry {
                object: shown_folder.clone(),
                account_sid,
            }
        } else {
            LogRefusal::OnTheWay
        };
        refusal.into_error_as(as_log(refused))
    })
}

/// Why a log's folder that does not resolve is not there.
enum Missing<'a> {
    /// These folders are not there, the first to make first.
    Folders(Vec<&'a Path>),
    /// A link on the way leads to nothing.
    DanglingLink(&'a Path),
    /// The drive or share the path is on is not there.
    Root(&'a Path),
    /// A file on the way, where a folder would be made.
    NotAFolder(&'a Path),
}

/// Why `folder`, which does not resolve, is not there: it and its ancestors, walked up to the first that is there.
fn missing(folder: &Path) -> Result<Missing<'_>> {
    let mut missing = Vec::new();
    for ancestor in folder.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(resolved) if resolved.is_dir() => break,
            Ok(_) => return Ok(Missing::NotAFolder(ancestor)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::os_at("resolve", ancestor, e)),
        }
        if ancestor.parent().is_none() {
            return Ok(Missing::Root(ancestor));
        }
        // An entry that is there but does not resolve is a link to what is not.
        if open_as_itself(ancestor)?.is_some() {
            return Ok(Missing::DanglingLink(ancestor));
        }
        missing.push(ancestor);
    }
    missing.reverse();
    Ok(Missing::Folders(missing))
}

/// The file at `path`, opened as itself (a link is not followed) for its permissions and attributes alone, or
/// `None` when nothing is there.
fn open_as_itself(path: &Path) -> Result<Option<fs::File>> {
    match OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::os_at("read the permissions of", path, e)),
    }
}

/// The file the shim makes at `path` in `folder`, as its permissions will be: the daemon's account owns it, and it
/// holds each entry of the folder that is passed on to files, whether or not the entry applies to the folder itself
/// (an entry that is inherit-only on the folder is the one to look for). `CREATOR OWNER` becomes the daemon's
/// account, as Windows makes it; `OWNER RIGHTS` is kept, as Windows keeps it. `CREATOR GROUP` is the primary group of
/// that account, which is not read and is not trusted: an entry for it that lets it tamper with the file is refused.
fn inherited_file(folder: &ObjectSecurity, daemon: &Sid, path: PathBuf) -> ObjectSecurity {
    let creator_owner = creator_owner();
    let dacl = folder
        .dacl
        .iter()
        .flatten()
        .filter(|ace| ace.flags & OBJECT_INHERIT_ACE != 0)
        .map(|ace| Ace {
            trustee: if ace.trustee == creator_owner {
                daemon.clone()
            } else {
                ace.trustee.clone()
            },
            flags: 0,
            ..ace.clone()
        })
        .collect();
    ObjectSecurity {
        path,
        owner: daemon.clone(),
        protected: false,
        kind: ObjectKind::File,
        dacl: Some(dacl),
    }
}

#[cfg(test)]
#[path = "log_tests.rs"]
mod log_tests;
