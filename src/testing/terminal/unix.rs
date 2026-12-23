use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

/// Both ends of a new pseudo-terminal, neither inherited by a child that is not given it.
pub(super) fn open() -> (File, File) {
    let (mut reader, mut program_end) = (-1, -1);
    // SAFETY: both out-pointers are valid; no name, settings or size is asked for.
    let made = unsafe {
        libc::openpty(
            &mut reader,
            &mut program_end,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(made, 0, "open a pseudo-terminal: {}", io::Error::last_os_error());
    // SAFETY: `openpty` just made both, and nothing else owns them.
    let ends = unsafe { [OwnedFd::from_raw_fd(reader), OwnedFd::from_raw_fd(program_end)] };
    let [reader, program_end] = ends.map(|end| {
        // SAFETY: `end` is open.
        let set = unsafe { libc::fcntl(end.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_ne!(set, -1, "keep the pseudo-terminal: {}", io::Error::last_os_error());
        File::from(end)
    });
    (reader, program_end)
}
