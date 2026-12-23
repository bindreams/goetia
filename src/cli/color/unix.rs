pub(super) use std::os::fd::AsFd as AsStream;

/// Whether `stream` takes ANSI codes: a terminal shows them with nothing to turn on, and anything else hands them on.
pub(super) fn take_ansi(_stream: &impl AsStream) -> bool {
    true
}
