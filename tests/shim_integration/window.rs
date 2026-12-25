//! `fixture`'s `window` mode: a daemon with a top-level window, which a `send-signal: wm-close` stop asks to close.
//!
//! `window <port> <record> <exits|ignores|hidden> [launcher]` makes its window, writes its pid to `<port>` once the
//! window is as the mode says, and records each `WM_CLOSE` it is posted in `<record>`:
//!
//! - `exits`: a shown window; on `WM_CLOSE` it records `daemon: exiting by the event` and exits 0.
//! - `ignores`: a shown window; `WM_CLOSE` changes nothing.
//! - `hidden`: a window that is never shown, and would exit as `exits` does.
//!
//! With `launcher` it starts a `window-worker` of the same record and mode, which reports in, and has no window of its
//! own; it exits 0 when the worker has. The worker takes 600 ms to exit, as `catch-worker` does.

use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::Duration;

use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GWL_STYLE, GetMessageW, GetWindowLongPtrW, MSG, SW_SHOWNORMAL,
    ShowWindow, WM_CLOSE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use crate::fixture::{FIXTURE, append_line, now_us};
use crate::support::sentinel::send_line;

/// The `window` and `window-worker` modes, with the arguments after the mode. Never returns.
pub fn run(args: &[String], role: &'static str) -> ! {
    let port: u16 = args[0].parse().expect("port");
    let record = PathBuf::from(&args[1]);
    let mode = args[2].as_str();
    if args.get(3).map(String::as_str) == Some("launcher") {
        let worker = std::process::Command::new(std::env::current_exe().expect("current_exe"))
            .args([FIXTURE, "window-worker"])
            .args(&args[..3])
            .status()
            .expect("run the worker");
        append_line(
            &record,
            "launcher",
            &format!("the worker ended with {:?}", worker.code()),
        );
        std::process::exit(0);
    }
    show_and_pump(port, &record, mode, role)
}

fn show_and_pump(port: u16, record: &Path, mode: &str, role: &str) -> ! {
    let shown = match mode {
        "exits" | "ignores" => true,
        "hidden" => false,
        other => panic!("`{other}` is not a window mode"),
    };
    // A class every process has, so that none is registered here.
    let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
    // SAFETY: `class` is NUL-terminated and outlives the call, and every other pointer may be null.
    let window = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            200,
            100,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        )
    };
    assert!(
        !window.is_null(),
        "CreateWindowExW: {}",
        std::io::Error::last_os_error()
    );
    if shown {
        // SAFETY: `window` is this thread's own.
        unsafe { ShowWindow(window, SW_SHOWNORMAL) };
    }
    // SAFETY: as above.
    let style = unsafe { GetWindowLongPtrW(window, GWL_STYLE) } as u32;
    assert_eq!(style & WS_VISIBLE != 0, shown, "the window's WS_VISIBLE style");
    send_line(port, &std::process::id().to_string());

    let mut message = MSG::default();
    // SAFETY: `message` is writable and outlives each call. The queue is this thread's own.
    while unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } > 0 {
        if message.message != WM_CLOSE {
            // SAFETY: a message just read.
            unsafe { DispatchMessageW(&message) };
            continue;
        }
        append_line(record, role, &format!("event=WM_CLOSE at_us={}", now_us()));
        if mode == "ignores" {
            continue;
        }
        if role == "worker" {
            std::thread::sleep(Duration::from_millis(600));
        }
        // SAFETY: the window is this thread's own.
        unsafe { DestroyWindow(window) };
        append_line(record, role, "exiting by the event");
        std::process::exit(0);
    }
    panic!("the message loop ended: {}", std::io::Error::last_os_error());
}
