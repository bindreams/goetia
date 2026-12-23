//! A terminal for a program under test to write to.

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::process::{Command, Output, Stdio};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use self::unix as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as platform;

/// A terminal: a pseudo-terminal on Unix, and on Windows the pipe that a mintty or MSYS terminal hands a program when
/// its pseudo console is off, which `is_terminal` calls a terminal too.
pub struct Terminal {
    /// The terminal's own end, where what a program writes is read.
    reader: File,
    /// The end a program has as its stdout or stderr.
    pub program_end: File,
}

/// Which of a program's streams is a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum On {
    Stdout,
    Stderr,
}

impl Terminal {
    pub fn open() -> Self {
        let (reader, program_end) = platform::open();
        Self { reader, program_end }
    }

    /// Runs `command` with the stream `on` on this terminal and the other on a pipe, and gives what it wrote to each.
    pub fn output(self, command: &mut Command, on: On) -> Output {
        /// Written behind the program's last byte, once it has exited: the end of a pseudo-terminal's output looks
        /// different on each system, and goetia never writes a NUL.
        const END: u8 = 0;

        let Self {
            mut reader,
            mut program_end,
        } = self;
        let terminal = Stdio::from(program_end.try_clone().expect("the program's end of the terminal"));
        let (stdout, stderr) = match on {
            On::Stdout => (terminal, Stdio::piped()),
            On::Stderr => (Stdio::piped(), terminal),
        };
        let child = command
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {command:?}: {e}"));

        std::thread::scope(|scope| {
            // Read while the program runs, which a full terminal would block.
            let shown = scope.spawn(move || {
                let mut shown = Vec::new();
                let mut buffer = [0; 4096];
                while shown.last() != Some(&END) {
                    let read = reader.read(&mut buffer).expect("read the terminal");
                    assert_ne!(read, 0, "the terminal ended with its program's end open");
                    shown.extend_from_slice(&buffer[..read]);
                }
                shown.pop();
                shown
            });
            let output = child.wait_with_output();
            // Before anything can fail: the reader waits for it.
            program_end.write_all(&[END]).expect("end the terminal's output");
            let shown = shown.join().expect("the terminal's reader");
            let mut output = output.expect("wait for the program");
            match on {
                On::Stdout => output.stdout = shown,
                On::Stderr => output.stderr = shown,
            }
            output
        })
    }
}
