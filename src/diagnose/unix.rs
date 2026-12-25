//! What Unix needs of a program.

use std::ffi::OsStr;
use std::fs::{Metadata, OpenOptions};
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use self::kernel::HEAD_BYTES;
use super::{Cwd, Seen, look};
use crate::error::Finding;

/// What is wrong with the program, which is the first of `programs`: Unix takes a path for one file alone.
/// An interpreter's path can be relative to `cwd`.
///
/// Only a file with no execute bit is called not executable: whether the daemon's account may use one is not looked at.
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

/// Whether `e`, of a look at a path, says that nothing is there: also where something on the way to it is a file.
pub(super) fn is_absent(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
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
/// line, whose carriage return, if it has one, is part of the name. `None` for one that the kernel does not take from
/// `head`.
fn interpreter_of(head: &[u8]) -> Option<PathBuf> {
    let line = kernel::line(head.strip_prefix(b"#!")?, (head.len() as u64) < HEAD_BYTES)?;
    let name = &line[line.iter().position(|byte| !is_blank(byte))?..];
    let end = name.iter().position(ends_a_word);
    let name = &name[..end.unwrap_or(name.len())];
    (!name.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(name)))
}

fn is_blank(byte: &u8) -> bool {
    matches!(byte, b' ' | b'\t')
}

fn ends_a_word(byte: &u8) -> bool {
    is_blank(byte) || *byte == 0
}

/// `exec_shell_imgact` in XNU's `bsd/kern/kern_exec.c`.
#[cfg(target_os = "macos")]
mod kernel {
    /// How much of a file the kernel reads to tell what it is.
    pub(super) const HEAD_BYTES: u64 = 512;

    /// The line that `text`, what follows `#!`, begins with: to a line feed or a `#`. The kernel does not run a script
    /// with neither, also where that is the `whole` rest of the file.
    pub(super) fn line(text: &[u8], _whole: bool) -> Option<&[u8]> {
        let end = text.iter().position(|byte| matches!(byte, b'\n' | b'#'))?;
        Some(&text[..end])
    }
}

/// `load_script` in Linux's `fs/binfmt_script.c`.
#[cfg(not(target_os = "macos"))]
mod kernel {
    /// How much of a file the kernel reads to tell what it is.
    pub(super) const HEAD_BYTES: u64 = 256;

    /// The line that `text`, what follows `#!`, begins with: to a line feed, or to the end of the file if this is the
    /// `whole` rest of it. Of a line that is cut off, the words that are not.
    pub(super) fn line(text: &[u8], whole: bool) -> Option<&[u8]> {
        let end = match text.iter().position(|byte| *byte == b'\n') {
            Some(end) => end,
            None if whole => text.len(),
            None => text.iter().rposition(super::ends_a_word)?,
        };
        Some(&text[..end])
    }
}

#[cfg(test)]
#[path = "unix_tests.rs"]
mod unix_tests;
