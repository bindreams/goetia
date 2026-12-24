//! What the kernel says of real child processes: nothing here needs root, launchd or a file outside the
//! process's own temporary directory.

use super::super::watch::watch_tests::{Held, xpcproxy_in};
use super::*;

/// A live child started at a `mach_absolute_time` between the reads either side of its spawn.
#[skuld::test]
fn a_live_process_started_between_two_clock_reads() {
    let before = now();
    let child = Held::new(0);
    let after = now();

    let started = started(child.pid()).expect("read").expect("a live process");

    assert!(
        before <= started && started <= after,
        "{before} <= {started} <= {after}"
    );
}

#[skuld::test]
fn a_live_process_reads_running_and_a_stopped_one_reads_stopped() {
    let running = Held::new(0);
    let stopped = Held::new(0).stopped();

    assert_eq!(self::stopped(running.pid()).expect("read"), Some(false));
    assert_eq!(self::stopped(stopped.pid()).expect("read"), Some(true));
}

/// A process that has exited and is not reaped is no process to `stopped`, and asking its path is no
/// error: `run` reads the path before the state.
#[skuld::test]
fn an_exited_unreaped_process_is_not_stopped_or_running_and_its_path_is_no_error() {
    let mut child = Held::new(0);
    let pid = child.pid();
    child.exit_unreaped();

    assert_eq!(stopped(pid).expect("read"), None);
    path_of(pid).expect("the path of a zombie is no error");
}

/// A pid that has been reaped is no process, for any read: the answer is not an error.
#[skuld::test]
fn a_reaped_pid_reads_as_none() {
    let mut child = Held::new(0);
    let pid = child.pid();
    child.finish();

    assert_eq!(started(pid).expect("read"), None);
    assert_eq!(stopped(pid).expect("read"), None);
    assert!(path_of(pid).expect("path").is_none());
}

#[skuld::test]
fn the_path_is_the_programs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let named = Held::at_xpcproxy(dir.path(), "a.label", "read _");
    let plain = Held::new(0);

    let named = path_of(named.pid()).expect("path").expect("a live process");
    let plain = path_of(plain.pid()).expect("path").expect("a live process");

    assert_eq!(named, xpcproxy_in(dir.path()));
    // `/bin/sh` is a stub that execs the selected shell: what the process is now is that shell's.
    assert_ne!(plain.file_name().and_then(|name| name.to_str()), Some("xpcproxy"));
}

#[skuld::test]
fn the_arguments_are_the_programs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut child = Held::at_xpcproxy(dir.path(), "a.label", "read _");

    assert_eq!(
        arguments_of(child.pid()),
        Some(vec!["xpcproxy".into(), "a.label".into()])
    );

    child.finish();
    assert_eq!(arguments_of(child.pid()), None, "a pid that was reaped");
}

#[skuld::test]
fn arguments_are_read_from_what_the_kernel_writes() {
    let written = |count: i32, rest: &[u8]| [&count.to_ne_bytes(), rest].concat();
    type Case = (&'static str, Vec<u8>, Option<Vec<OsString>>);
    let cases: [Case; 6] = [
        (
            "a launch before its exec",
            written(2, b"/usr/libexec/xpcproxy\0\0\0xpcproxy\0a.label\0PATH=/bin\0"),
            Some(vec!["xpcproxy".into(), "a.label".into()]),
        ),
        (
            "an empty argument",
            written(3, b"/bin/x\0\0x\0\0last\0A=b\0"),
            Some(vec!["x".into(), "".into(), "last".into()]),
        ),
        ("no argument", written(0, b"/bin/x\0\0A=b\0"), Some(vec![])),
        ("bytes that end in an argument", written(2, b"/bin/x\0x\0las"), None),
        ("bytes that end in the count", vec![2, 0], None),
        ("a count below zero", written(-1, b"/bin/x\0x\0"), None),
    ];
    for (what, written, expected) in cases {
        assert_eq!(arguments_in(&written), expected, "{what}");
    }
}
