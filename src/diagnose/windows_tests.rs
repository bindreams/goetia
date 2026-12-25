use super::*;

/// Only an answer about the path itself says that nothing is there. Rust gives one kind to these and to a share or a
/// drive that cannot be reached.
#[skuld::test]
fn only_a_path_that_was_looked_up_is_absent() {
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_BAD_NET_NAME, ERROR_BAD_NETPATH, ERROR_DIRECTORY, ERROR_FILE_NOT_FOUND,
        ERROR_INVALID_DRIVE, ERROR_PATH_NOT_FOUND,
    };
    for (code, absent) in [
        (ERROR_FILE_NOT_FOUND, true),
        (ERROR_PATH_NOT_FOUND, true),
        // Something on the way to it is a file.
        (ERROR_DIRECTORY, true),
        (ERROR_BAD_NETPATH, false),
        (ERROR_BAD_NET_NAME, false),
        (ERROR_INVALID_DRIVE, false),
        (ERROR_ACCESS_DENIED, false),
    ] {
        let e = io::Error::from_raw_os_error(code as i32);
        assert_eq!(is_absent(&e), absent, "{e:?}");
    }
}
