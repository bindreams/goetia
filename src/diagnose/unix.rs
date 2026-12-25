//! What Unix needs of a program.

use std::ffi::OsStr;
use std::fs::{Metadata, OpenOptions};
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use super::{Cwd, Seen, look};
use crate::error::Finding;

/// How much of a file the kernel reads to tell what it is.
const HEAD_BYTES: u64 = 256;

/// What is wrong with the program, which is the first of `programs`: Unix takes a path for one file alone.
/// An interpreter's path can be relative to `cwd`.
///
/// The file is not executable if nobody has an execute bit: which account has one that it cannot use is not looked at.
pub(super) fn program(programs: &[PathBuf], cwd: &Cwd) -> Option<Finding> {
    let path = programs.first()?.clone();
    match look(&path)? {
        Seen::Nothing => Some(Finding::ProgramMissing { path }),
        Seen::Something(found) if !found.is_file() => Some(Finding::NotAFile { path }),
        Seen::Something(found) if !is_executable(&found) => Some(Finding::NotExecutable { path }),
        Seen::Something(_) => {
            let interpreter = interpreter_of(&head(&path).ok()?)?;
            let named = match cwd {
                Cwd::Default => Path::new("/").join(&interpreter),
                Cwd::Spec(cwd) => cwd.join(&interpreter),
                Cwd::Other if interpreter.is_absolute() => interpreter.clone(),
                Cwd::Other => return None,
            };
            match look(&named)? {
                Seen::Nothing => Some(Finding::InterpreterMissing {
                    program: path,
                    interpreter,
                }),
                Seen::Something(found) if found.is_file() && is_executable(&found) => None,
                Seen::Something(_) => Some(Finding::InterpreterNotExecutable {
                    program: path,
                    interpreter,
                }),
            }
        }
    }
}

fn is_executable(file: &Metadata) -> bool {
    file.permissions().mode() & 0o111 != 0
}

/// The first [`HEAD_BYTES`] of `path`. A FIFO that has taken the place of the file since it was looked at does not block
/// the open.
fn head(path: &Path) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)?;
    let mut head = Vec::new();
    file.take(HEAD_BYTES).read_to_end(&mut head)?;
    Ok(head)
}

/// The interpreter the `#!` line of a file that begins with `head` names. It ends at the first space or tab, or with the
/// line, whose carriage return, if it has one, is part of the name. `None` for one that `head` cuts off.
fn interpreter_of(head: &[u8]) -> Option<PathBuf> {
    let blank = |byte: &u8| matches!(byte, b' ' | b'\t');
    let line = head.strip_prefix(b"#!")?;
    let name = &line[line.iter().position(|byte| !blank(byte))?..];
    let end = match name.iter().position(|byte| blank(byte) || matches!(byte, b'\n' | 0)) {
        Some(end) => end,
        None if (head.len() as u64) < HEAD_BYTES => name.len(),
        None => return None,
    };
    (end > 0).then(|| PathBuf::from(OsStr::from_bytes(&name[..end])))
}

#[cfg(test)]
#[path = "unix_tests.rs"]
mod unix_tests;
