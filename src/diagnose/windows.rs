//! What Windows needs of a program.

use std::path::{Path, PathBuf};

use crate::error::Finding;

/// What is wrong with the program that Windows found none of `programs` to be.
pub(super) fn program(programs: &[PathBuf], _cwd: Option<&Path>) -> Option<Finding> {
    super::missing(programs)
}
