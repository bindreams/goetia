//! Errors that tell more than one failure in one message, carried through an [`io::Error`].

use std::fmt;
use std::io;

use super::Hint;
use super::report::Pieces;

/// An error that states several failures in its message, and so is not on any `source()` chain: what
/// [`Carrier`] carries. Its shape is stated only by [`pieces`](Composite::pieces), which its `Display` and
/// every walk read.
pub(crate) trait Composite: std::error::Error + Send + Sync + 'static {
    /// What `Display` renders: its text and the errors set inside it, each a cause or only mentioned.
    fn pieces(&self) -> Pieces<'_>;

    /// What to do about it, as [`Error::hints`](super::Error::hints) says: `Display` leaves it out.
    fn hints(&self) -> Vec<Hint<'_>> {
        Vec::new()
    }
}

/// The payload of the [`io::Error`] that carries a [`Composite`], for a caller that passes failures through
/// `io::Result`. [`parts`](super::report::parts) reads it once, whatever the composite is.
#[derive(Debug)]
pub(crate) struct Carrier(Box<dyn Composite>);

impl Carrier {
    pub(super) fn composite(&self) -> &dyn Composite {
        &*self.0
    }
}

impl fmt::Display for Carrier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for Carrier {}

/// `composite` as an [`io::Error`] of `kind`.
pub(crate) fn carry(kind: io::ErrorKind, composite: impl Composite) -> io::Error {
    io::Error::new(kind, Carrier(Box::new(composite)))
}

/// A failure in goetia's own words, and what to do about it.
#[derive(Debug)]
struct Advised {
    text: String,
    hint: Hint<'static>,
}

impl Composite for Advised {
    fn pieces(&self) -> Pieces<'_> {
        Pieces::new().text(self.text.as_str())
    }

    fn hints(&self) -> Vec<Hint<'_>> {
        vec![self.hint.clone()]
    }
}

impl fmt::Display for Advised {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.pieces().fmt(f)
    }
}

impl std::error::Error for Advised {}

/// `text` as an [`io::Error`] of `kind`, whose [`report`](super::Error::report) has `hint` after it.
pub(crate) fn advised(kind: io::ErrorKind, text: impl Into<String>, hint: impl Into<Hint<'static>>) -> io::Error {
    carry(
        kind,
        Advised {
            text: text.into(),
            hint: hint.into(),
        },
    )
}

/// The `T` that `e` carries as a composite, if it does.
pub(crate) fn carried_composite<T: Composite>(e: &io::Error) -> Option<&T> {
    let carrier = e.get_ref()?.downcast_ref::<Carrier>()?;
    (carrier.composite() as &(dyn std::error::Error + 'static)).downcast_ref::<T>()
}
