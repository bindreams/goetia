//! Judges a daemon's own `logs:` path at install; the shim opens it as the daemon's account and refuses a link at
//! its name. The log's folder is the one the name is looked up in after links are followed; it is judged strictly
//! ([`ObjectKind::TargetFolder`]), every folder above it as any folder and every link on the way as one that nobody
//! else may retarget ([`ObjectKind::Link`]). A log that exists is judged by its own permissions and refused if it is
//! a link or has more than one name; one that does not is judged by what it would inherit ([`inherited_file`]). A
//! missing folder is refused, and so is a name with a stream in it.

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
use crate::error::{Hint, LogRefusal, MissingLogFolder, OWN_LOG, is_escaped};
use crate::spec::Id;

/// `OBJECT_INHERIT_ACE`: the entry is passed on to the files made in the folder it is on.
const OBJECT_INHERIT_ACE: u8 = 0x01;

/// Judges `log`, the `logs:` path of the daemon `id`, which runs as `daemon`, whatever a manager's
/// [`CheckPermissions`] is: no caller vouches for a path the user names. A refusal for the permissions of a folder
/// on the way, of the log's own folder or of the log is [`Error::FolderUnsafe`] for a daemon's log, naming what was
/// refused ([`LogRefusal`]); a folder that does not exist, under folders that pass, is [`Error::LogFolderMissing`],
/// with the statements that make it; one for what the path is or where is [`Error::Invalid`]. Nothing is made. The
/// refusal names the daemon's account by its SID's name, or by `given_name` (the install's) when the SID has none yet
/// (a virtual account before its service exists).
pub(crate) fn check_log(id: &Id, log: &Path, daemon: &Sid, given_name: &str) -> Result<()> {
    let refuse_with = |message: String, hints: &[&'static str]| Error::Invalid {
        daemon: id.to_string(),
        message,
        hints: hints.iter().copied().map(Hint::new).collect(),
        source: None,
    };
    let refuse = |message: String| refuse_with(message, &[]);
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

    let not_a_folder = |object: &Path| {
        refuse(format!(
            "`logs: {}` is in {}, which is not a folder",
            log.display(),
            display_path(object).display()
        ))
    };
    let as_log = |refused: LogRefusal| FolderRole::DaemonLog {
        daemon: daemon_name.clone(),
        refused,
    };
    let unsafe_as_log = |refusal: Unsafe, refused: LogRefusal| refusal.into_error_as(as_log(refused));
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
    let missing_refusal = |missing: Missing| match missing {
        Missing::Folders {
            missing,
            above,
            above_final,
        } => {
            // The statements make the path pass only where what they make it in passes.
            match system::read_chain_through(above, &above_final).map_err(on_volume) {
                Err(e) => return e,
                Ok(chain) => {
                    if let Err(refusal) = verdict(&chain, Some(daemon)) {
                        return unsafe_as_log(refusal, LogRefusal::Permissions);
                    }
                }
            }
            let shown: Vec<PathBuf> = missing.iter().map(|made| display_path(made)).collect();
            // A statement names a folder as text, in which a path that is not Unicode would name another.
            let Some(folders) = shown.iter().map(|made| made.to_str()).collect::<Option<Vec<&str>>>() else {
                return refuse_with(
                    format!(
                        "`logs: {}` is in a folder that does not exist ({}), and goetia does not make it. Its path is \
                         not valid Unicode, so no statement can be printed to make it",
                        log.display(),
                        shown[0].display(),
                    ),
                    &["Name a `logs:` path that is valid Unicode", OWN_LOG],
                );
            };
            // The report escapes such a character, and pasted, the escape names another folder.
            if folders.iter().any(|made| made.chars().any(is_escaped)) {
                return refuse_with(
                    format!(
                        "`logs: {}` is in a folder that does not exist ({}), and goetia does not make it. Its path \
                         holds a character that is escaped when printed, so no statement can be printed to make it",
                        log.display(),
                        shown[0].display(),
                    ),
                    &["Name a `logs:` path with no such character", OWN_LOG],
                );
            }
            Error::LogFolderMissing(Box::new(MissingLogFolder {
                daemon: id.to_string(),
                log: log.to_path_buf(),
                missing: shown[0].clone(),
                account: daemon_name.clone(),
                statements: missing_folder_statements(&folders, &sid_display(daemon)),
            }))
        }
        Missing::DanglingLink(link) => refuse_with(
            format!(
                "`logs: {}` is in a folder that does not exist: {} is a link that leads to nothing, and goetia makes no \
                 folder",
                log.display(),
                display_path(link).display()
            ),
            &["Remove the link, or name another `logs:` path", OWN_LOG],
        ),
        Missing::Root(root) => refuse_with(
            format!(
                "`logs: {}` is on {}, a drive or share that is not there",
                log.display(),
                display_path(root).display()
            ),
            &["Name a `logs:` path on a drive or share that is there", OWN_LOG],
        ),
        Missing::NotAFolder(object) => not_a_folder(object),
    };
    let final_folder = match locate(folder)? {
        LocateOutcome::Found(final_folder) => final_folder,
        LocateOutcome::Missing(missing) => return Err(missing_refusal(missing)),
    };
    let shown_folder = display_path(&final_folder);

    let mut own = read_path(&final_folder).map_err(on_volume)?;
    if own.kind != ObjectKind::Folder {
        return Err(not_a_folder(&final_folder));
    }
    let made = inherited_file(&own, daemon, shown_folder.join(name));
    own.kind = ObjectKind::TargetFolder;
    let mut chain = system::read_chain_through(folder, &final_folder).map_err(on_volume)?;
    chain.insert(0, own);

    match open_as_itself(&absolute)? {
        None => chain.push(made),
        Some(file) => {
            let info = standard_info(&file).map_err(|e| Error::os_at("read", &absolute, e))?;
            if is_link(&file).map_err(|e| Error::os_at("read the type of", &absolute, e))? {
                return Err(refuse_with(
                    format!(
                        "`logs: {}` is a link, which the daemon's log does not follow",
                        log.display()
                    ),
                    &["Remove it, or name the file the log is to be in"],
                ));
            }
            if info.Directory {
                return Err(refuse(format!(
                    "`logs: {}` is a folder; name the file the log is to be in",
                    log.display()
                )));
            }
            if info.NumberOfLinks > 1 {
                return Err(refuse_with(
                    format!(
                        "`logs: {}` has more than one name (a hard link), so appending to it may change a file that is \
                         somewhere else",
                        log.display()
                    ),
                    &["Delete the extra names, or name another file"],
                ));
            }
            chain.push(read_object(&file, display_path(&absolute))?);
        }
    }

    verdict(&chain, Some(daemon)).map_err(|refusal| unsafe_as_log(refusal, LogRefusal::Permissions))
}

/// The Windows PowerShell statements, one to a line, that make `folders` (missing, the outermost first), each owned by
/// Administrators and with rights for SYSTEM, Administrators and the daemon's account (`daemon_sid`, as `S-1-5-...`)
/// alone, passed on to what is made in it. Written with SIDs, which no language of Windows changes and which need no
/// name: a virtual account's has none before its service exists, and `icacls` refuses to grant it (measured: "No
/// mapping between account names and security IDs", exit 1332).
///
/// Each folder is made with its security at once (`Directory.CreateDirectory` with a `DirectorySecurity`, which only
/// .NET Framework has: not PowerShell 7), and no statement acts on a path after it: a folder or a junction put there in
/// between, or before, is left as it is (measured), so nothing it leads to is changed, and the next install judges it.
/// Setting Administrators as the owner needs an elevated token; without one nothing is made (measured: "This security
/// ID may not be assigned as the owner of this object"). A folder is named as it is, never in the `\\?\` form, which
/// Windows PowerShell 5.1 refuses ("Illegal characters in path"); a path of 391 characters is made where long paths
/// are enabled (both measured). The session variable is named for goetia, so that a paste overwrites no `$acl` of the
/// user's.
pub(crate) fn missing_folder_statements(folders: &[&str], daemon_sid: &str) -> Vec<String> {
    const SYSTEM: &str = "S-1-5-18";
    const ADMINISTRATORS: &str = "S-1-5-32-544";
    let rule = |sid: &str, rights: &str| {
        format!(
            "$goetiaLogAcl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule(\
             [System.Security.Principal.SecurityIdentifier]'{sid}', '{rights}', 'ContainerInherit, ObjectInherit', \
             'None', 'Allow')))"
        )
    };
    let mut statements = vec![
        "$goetiaLogAcl = New-Object System.Security.AccessControl.DirectorySecurity".to_string(),
        format!("$goetiaLogAcl.SetOwner([System.Security.Principal.SecurityIdentifier]'{ADMINISTRATORS}')"),
        "$goetiaLogAcl.SetAccessRuleProtection($true, $false)".to_string(),
        rule(SYSTEM, "FullControl"),
        rule(ADMINISTRATORS, "FullControl"),
    ];
    if ![SYSTEM, ADMINISTRATORS].contains(&daemon_sid) {
        statements.push(rule(daemon_sid, "Modify"));
    }
    statements.extend(folders.iter().map(|folder| {
        format!(
            "[System.IO.Directory]::CreateDirectory({}, $goetiaLogAcl)",
            powershell_quoted(folder)
        )
    }));
    statements
}

/// `path` as a PowerShell string that holds it as it is: in single quotes, in which nothing is expanded, with each
/// character PowerShell reads as a single quote (`'` and the typographic `‘’‚‛`) doubled.
fn powershell_quoted(path: &str) -> String {
    let mut quoted = String::from("'");
    for c in path.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

/// Why a log's folder that does not resolve is not there.
enum Missing<'a> {
    /// These folders are not there, the first to make first; at least one.
    Folders {
        missing: Vec<&'a Path>,
        /// The folder the first is to be made in, as given.
        above: &'a Path,
        /// Its final path, as the walk resolved it.
        above_final: PathBuf,
    },
    /// A link on the way leads to nothing.
    DanglingLink(&'a Path),
    /// The drive or share the path is on is not there.
    Root(&'a Path),
    /// A file on the way, where a folder would be made.
    NotAFolder(&'a Path),
}

/// What [`locate`] found of a log's folder.
enum LocateOutcome<'a> {
    /// The folder is there, at this final path (links resolved).
    Found(PathBuf),
    /// It is not, for this reason.
    Missing(Missing<'a>),
}

/// Resolves `folder`, or says why it is not there: it and its ancestors, walked up to the first that is there.
fn locate(folder: &Path) -> Result<LocateOutcome<'_>> {
    let mut missing = Vec::new();
    let mut ancestor = folder;
    loop {
        match fs::canonicalize(ancestor) {
            Ok(resolved) => {
                let is_dir = fs::metadata(&resolved)
                    .map_err(|e| Error::os_at("read the type of", &resolved, e))?
                    .is_dir();
                if !is_dir {
                    return Ok(LocateOutcome::Missing(Missing::NotAFolder(ancestor)));
                }
                if missing.is_empty() {
                    return Ok(LocateOutcome::Found(resolved));
                }
                missing.reverse();
                return Ok(LocateOutcome::Missing(Missing::Folders {
                    missing,
                    above: ancestor,
                    above_final: resolved,
                }));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::os_at("resolve", ancestor, e)),
        }
        let Some(parent) = ancestor.parent() else {
            return Ok(LocateOutcome::Missing(Missing::Root(ancestor)));
        };
        // An entry that is there but does not resolve is a link to what is not.
        if open_as_itself(ancestor)?.is_some() {
            return Ok(LocateOutcome::Missing(Missing::DanglingLink(ancestor)));
        }
        missing.push(ancestor);
        ancestor = parent;
    }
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
