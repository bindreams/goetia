//! What Windows needs of a program.

use std::io;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::{ERROR_DIRECTORY, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};

use super::Cwd;
use crate::error::Finding;

/// What is wrong with the program that Windows found none of `programs` to be.
pub(super) fn program(programs: &[PathBuf], _cwd: &Cwd) -> Option<Finding> {
    super::missing(programs)
}

/// Whether `e`, of a look at a path, says that nothing is there. [`io::ErrorKind::NotFound`] does not: it also stands for
/// a share or a drive that cannot be reached.
pub(super) fn is_absent(e: &io::Error) -> bool {
    let absent = [ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_DIRECTORY];
    e.raw_os_error().is_some_and(|code| absent.contains(&(code as u32)))
}

#[cfg(test)]
#[path = "windows_tests.rs"]
mod windows_tests;
