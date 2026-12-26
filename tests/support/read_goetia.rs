//! A `goetia` child process whose stderr a test reads while it runs.

use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};

/// A `goetia` child whose stderr the test reads as it is written.
pub struct ReadGoetia {
    child: Child,
    stderr: Box<dyn Iterator<Item = String>>,
}

impl ReadGoetia {
    pub fn spawn(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_goetia"))
            .args(args)
            .env_remove("FORCE_COLOR")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("spawn goetia {args:?}: {e}"));
        let stderr = child.stderr.take().expect("stderr is piped");
        Self {
            child,
            stderr: Box::new(BufReader::new(stderr).lines().map_while(Result::ok)),
        }
    }

    /// The next line; a child that ends without one fails the test.
    #[track_caller]
    pub fn next_line(&mut self) -> String {
        self.stderr.next().expect("the child ended without a line on stderr")
    }

    /// The line that ends with `note`, once the child has written it; a child that ends without it fails the test.
    #[track_caller]
    pub fn read_up_to(&mut self, note: &str) -> String {
        let mut before = Vec::new();
        for line in self.stderr.by_ref() {
            if line.ends_with(note) {
                return line;
            }
            before.push(line);
        }
        panic!("the child ended without saying {note:?}, so it did not wait; it said: {before:?}");
    }

    /// The child's exit code, and what it still said. Its stderr is read to the end first, so that nothing it writes
    /// meets a closed pipe.
    pub fn end(mut self) -> (Option<i32>, Vec<String>) {
        let said = self.stderr.collect();
        let status = self.child.wait().expect("wait for the child");
        (status.code(), said)
    }
}
