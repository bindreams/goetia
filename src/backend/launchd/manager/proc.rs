//! What the kernel says of the process a launch is: its arguments, where it runs from, when it
//! started, and whether it is stopped. A launch is told from any other process by these
//! (see [`mod@super::launch`]), not by anything `launchctl print` says, which lags the launch.
//!
//! Every read answers `None` for a process that is not there: no such pid, or one that has exited and is
//! not yet reaped. Any other failure is an error, a refused read included, except of [`arguments_of`].
//!
//! A read by pid says nothing of the process the pid was given to unless the process is still the same
//! one: a read counts only if a watch shows no exit for the pid after it ([`super::launch::seen`]).

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;

/// `mach_absolute_time`: the clock a process's start is stamped with.
pub(super) fn now() -> u64 {
    // libc deprecates it in favor of the `mach2` crate, which would be one more direct dependency for this
    // one call; the symbol is the same.
    #[allow(deprecated)]
    // SAFETY: takes no arguments and reads no memory of ours.
    unsafe {
        libc::mach_absolute_time()
    }
}

/// What a launch runs until it execs into the job's program.
pub(super) const XPCPROXY: &str = "/usr/libexec/xpcproxy";

/// The arguments `pid` was started with, its name for itself among them, or `None` where the kernel does not
/// give them. It does not say why: a process that is not there and one it refuses to describe have one answer.
pub(super) fn arguments_of(pid: u32) -> Option<Vec<OsString>> {
    let mut most: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name has two integers, and `most` is valid for the `size` bytes `KERN_ARGMAX` writes.
    let read = unsafe {
        libc::sysctl(
            [libc::CTL_KERN, libc::KERN_ARGMAX].as_mut_ptr(),
            2,
            (&raw mut most).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    let mut buffer = vec![0u8; usize::try_from(most).ok()?];
    let mut size = buffer.len();
    // SAFETY: the name has three integers, and `buffer` is valid for the `size` bytes that may be written.
    let read = unsafe {
        libc::sysctl(
            [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int].as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    arguments_in(&buffer[..size])
}

/// The arguments in what `KERN_PROCARGS2` writes: how many there are, the path that was executed, NULs up to an
/// aligned address, then each argument and the environment, each ended by a NUL. `None` for bytes that end first.
fn arguments_in(written: &[u8]) -> Option<Vec<OsString>> {
    let (count, rest) = written.split_first_chunk()?;
    let count = usize::try_from(libc::c_int::from_ne_bytes(*count)).ok()?;
    let rest = &rest[rest.iter().position(|&byte| byte == 0)?..];
    let mut rest = &rest[rest.iter().position(|&byte| byte != 0)?..];
    (0..count)
        .map(|_| {
            let end = rest.iter().position(|&byte| byte == 0)?;
            let argument = OsString::from_vec(rest[..end].to_vec());
            rest = &rest[end + 1..];
            Some(argument)
        })
        .collect()
}

/// The path of the executable of `pid`, or `None` if there is no such process. A launch runs [`XPCPROXY`]
/// until it execs into the job's program.
pub(super) fn path_of(pid: u32) -> io::Result<Option<PathBuf>> {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buffer` is valid for the `buffer.len()` bytes `proc_pidpath` may write.
    let length = unsafe { libc::proc_pidpath(pid as libc::c_int, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if length <= 0 {
        return none_if_gone(io::Error::last_os_error());
    }
    buffer.truncate(length as usize);
    Ok(Some(PathBuf::from(OsString::from_vec(buffer))))
}

/// When `pid` started, in `mach_absolute_time` units: the same clock as [`now`]. `None` if there is no
/// such process. Read through `proc_pid_rusage`, which answers for a process that is still `xpcproxy`; of
/// the state, only [`stopped`] is read, and only after the exec.
pub(super) fn started(pid: u32) -> io::Result<Option<u64>> {
    // SAFETY: an all-zero `rusage_info_v0` is a valid place to read one into.
    let mut usage: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is a `rusage_info_v0`, the flavor named, and `proc_pid_rusage` writes only that.
    let read = unsafe { libc::proc_pid_rusage(pid as libc::c_int, libc::RUSAGE_INFO_V0, (&raw mut usage).cast()) };
    if read != 0 {
        return none_if_gone(io::Error::last_os_error());
    }
    Ok(Some(usage.ri_proc_start_abstime))
}

/// Whether the kernel has `pid` stopped (`SSTOP`): a held launch is, from its exec until it is continued.
/// `None` if there is no such process, or it has exited. Read through `proc_pidinfo`, not `sysctl`, whose
/// `p_stat` was seen reading running on a held launch. Not a fact of a process that has not exec'd yet:
/// `run` reads it after the first exec only.
pub(super) fn stopped(pid: u32) -> io::Result<Option<bool>> {
    let pid = pid as libc::c_int;
    // SAFETY: an all-zero `proc_bsdinfo` is a valid place to read one into.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is valid for `size` bytes, which is what `PROC_PIDTBSDINFO` writes.
    let written = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if written <= 0 {
        return none_if_gone(io::Error::last_os_error());
    }
    if written != size {
        return Err(io::Error::other(format!(
            "proc_pidinfo wrote {written} bytes of {size} for process {pid}"
        )));
    }
    Ok((info.pbi_status != libc::SZOMB).then_some(info.pbi_status == libc::SSTOP))
}

/// `None` for `ESRCH`, which a process that is gone answers; any other failure is the error.
fn none_if_gone<T>(error: io::Error) -> io::Result<Option<T>> {
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(None)
    } else {
        Err(error)
    }
}

#[cfg(test)]
#[path = "proc_tests.rs"]
mod proc_tests;
