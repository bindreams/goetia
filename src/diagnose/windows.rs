//! What Windows needs of a program.

use std::path::PathBuf;

use super::Cwd;
use crate::error::Finding;

/// What is wrong with the program that Windows found none of `programs` to be.
pub(super) fn program(programs: &[PathBuf], _cwd: &Cwd) -> Option<Finding> {
    super::missing(programs)
}
