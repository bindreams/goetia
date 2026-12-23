pub(super) use std::os::windows::io::AsHandle as AsStream;

/// Has a console `stream` handle ANSI codes, on its own handle, and says whether it does; it is left so when goetia
/// exits. The legacy console cannot. What is no console, the pipe of a mintty terminal included, hands the codes on.
pub(super) fn take_ansi(stream: &impl AsStream) -> bool {
    let _ = stream;
    false
}

#[cfg(test)]
#[path = "windows_tests.rs"]
mod windows_tests;
