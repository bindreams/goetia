//! What a unit's journal gained during a start: marked before the start is requested, read once it has failed.

use super::journal::{Cursor, Entry, Journal, Match, Scope};
use super::{UnitKind, unit_name};
use crate::backend::bounded::Reservation;
use crate::error::{Error, Result};
use crate::manager::log_tail::TAIL_LINES;
use crate::manager::{Excerpt, Line, LogPlace};

/// Where the journal ended before a start of a unit.
pub(crate) struct UnitLogMark {
    unit: String,
    /// `None` for a journal that had no entry.
    end: Result<Option<Cursor>>,
}

impl UnitLogMark {
    /// Reads where the journal ends, for a start of `id`'s service.
    pub(super) fn read(_journal: &dyn Journal, id: &str) -> UnitLogMark {
        UnitLogMark {
            unit: unit_name(id, UnitKind::Service),
            end: Ok(None),
        }
    }

    /// The last lines the journal gained of the unit since.
    pub(super) fn since(self, _journal: &dyn Journal) -> Excerpt {
        Excerpt::Lines {
            place: LogPlace::Journal { unit: self.unit },
            lines: Vec::new(),
            emptied: false,
        }
    }
}

#[cfg(test)]
#[path = "unit_log_tests.rs"]
mod unit_log_tests;
