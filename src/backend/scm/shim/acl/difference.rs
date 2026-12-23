//! What differs between the owner and permissions a folder has and those goetia gives it, in words, for the
//! refusal of one of goetia's own folders.

use std::collections::BTreeSet;

use super::{
    Ace, FILE_ALL_ACCESS, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, INHERIT_ONLY_ACE, ObjectSecurity, Sid, map_generic,
};

const OBJECT_INHERIT_ACE: u8 = 0x01;
const CONTAINER_INHERIT_ACE: u8 = 0x02;
const NO_PROPAGATE_INHERIT_ACE: u8 = 0x04;
const INHERITED_ACE: u8 = 0x10;

/// The sets of rights Windows' own permission dialog names, the widest first.
const NAMED_SETS: [(u32, &str); 4] = [
    (FILE_ALL_ACCESS, "full control"),
    (0x13_01BF, "modify"),
    (FILE_GENERIC_READ | FILE_GENERIC_EXECUTE, "read and execute"),
    (FILE_GENERIC_READ, "read"),
];

/// Each right on a folder.
const RIGHTS: [(u32, &str); 14] = [
    (0x1, "list the folder"),
    (0x2, "create files"),
    (0x4, "create folders"),
    (0x8, "read extended attributes"),
    (0x10, "write extended attributes"),
    (0x20, "traverse the folder"),
    (0x40, "delete what is in it"),
    (0x80, "read attributes"),
    (0x100, "write attributes"),
    (0x1_0000, "delete"),
    (0x2_0000, "read permissions"),
    (0x4_0000, "change permissions"),
    (0x8_0000, "take ownership"),
    (0x10_0000, "synchronize"),
];

/// What of `actual` is not as `wanted`, one line each: the owner, inheritance, each entry that should not be there and
/// each that is missing. `unknown` is the types of the entries that `actual` leaves out, as goetia does not know them.
/// Empty exactly when there is none of those and [`is_as_wanted`](super::protected::is_as_wanted) accepts `actual`.
/// `wanted` is protected and its entries are its own, as those of everything goetia makes are. `name` names an account.
///
/// An inherited entry is compared as if it were the folder's own: the line on inheritance says that it is not.
pub(crate) fn differences(
    actual: &ObjectSecurity,
    unknown: &[u8],
    wanted: &ObjectSecurity,
    name: impl Fn(&Sid) -> String,
) -> Vec<String> {
    debug_assert!(wanted.protected && wanted.dacl.iter().flatten().all(|ace| ace.flags & INHERITED_ACE == 0));
    let mut lines = Vec::new();
    if actual.owner != wanted.owner {
        lines.push(format!(
            "owner: {}; goetia sets {}",
            name(&actual.owner),
            name(&wanted.owner)
        ));
    }
    if !actual.protected {
        lines.push(
            "inheritance is on: the folder takes permissions from the folder it is in; goetia turns that off"
                .to_string(),
        );
    }
    let Some(found) = &actual.dacl else {
        lines.push("the folder has no permission list, so every account has full control".to_string());
        return lines;
    };
    if actual.protected && found.iter().any(|ace| ace.flags & INHERITED_ACE != 0) {
        lines.push("some permissions are marked as inherited; goetia sets each on the folder itself".to_string());
    }

    let mut missing: Vec<&Ace> = wanted.dacl.iter().flatten().collect();
    for ace in found {
        let own = Ace {
            flags: ace.flags & !INHERITED_ACE,
            ..ace.clone()
        };
        match missing.iter().position(|wanted| **wanted == own) {
            Some(at) => {
                missing.remove(at);
            }
            None => lines.push(format!("should not be there: {}", entry(&own, &name))),
        }
    }
    lines.extend(
        unknown
            .iter()
            .map(|kind| format!("should not be there: an entry of a kind goetia does not know (type {kind})")),
    );
    lines.extend(missing.into_iter().map(|ace| format!("missing: {}", entry(ace, &name))));
    lines
}

/// Whether a file that inherits its permissions from the folder has others from `actual` than it would from `wanted`.
/// With no DACL in `actual`, what the files have is not known from it, and the answer is that they do.
pub(crate) fn files_inherit_otherwise(actual: &ObjectSecurity, wanted: &ObjectSecurity) -> bool {
    let for_files = |folder: &ObjectSecurity| {
        let entries = folder.dacl.iter().flatten();
        let entries = entries
            .filter(|ace| ace.flags & OBJECT_INHERIT_ACE != 0)
            .map(|ace| Ace {
                flags: 0,
                mask: map_generic(ace.mask),
                ..ace.clone()
            });
        entries.collect::<BTreeSet<_>>()
    };
    actual.dacl.is_none() || for_files(actual) != for_files(wanted)
}

fn entry(ace: &Ace, name: impl Fn(&Sid) -> String) -> String {
    format!(
        "{} {}{}: {} ({})",
        name(&ace.trustee),
        if ace.allow { "allowed" } else { "denied" },
        if ace.conditional { ", under a condition" } else { "" },
        rights(ace.mask),
        reach(ace.flags)
    )
}

/// The rights in `mask`: the widest named set in it, then each right beyond that.
fn rights(mask: u32) -> String {
    let mut left = map_generic(mask);
    let mut words = Vec::new();
    if let Some((set, word)) = NAMED_SETS.iter().find(|(set, _)| left & set == *set) {
        words.push(word.to_string());
        left &= !set;
    }
    for (right, word) in RIGHTS {
        if left & right != 0 {
            words.push(word.to_string());
            left &= !right;
        }
    }
    if left != 0 {
        words.push(format!("other rights ({left:#x})"));
    }
    if words.is_empty() {
        return "nothing".to_string();
    }
    words.join(", ")
}

/// What an entry with `flags` on a folder applies to.
fn reach(flags: u8) -> String {
    let inside = match (flags & OBJECT_INHERIT_ACE != 0, flags & CONTAINER_INHERIT_ACE != 0) {
        (true, true) => Some("everything in it"),
        (true, false) => Some("the files in it"),
        (false, true) => Some("the folders in it"),
        (false, false) => None,
    };
    let mut reach = match (inside, flags & INHERIT_ONLY_ACE != 0) {
        (Some(inside), false) => format!("this folder and {inside}"),
        (Some(inside), true) => format!("{inside}, not the folder itself"),
        (None, false) => "this folder only".to_string(),
        (None, true) => "nothing".to_string(),
    };
    if inside.is_some() && flags & NO_PROPAGATE_INHERIT_ACE != 0 {
        reach.push_str(", one level down");
    }
    reach
}

#[cfg(test)]
#[path = "difference_tests.rs"]
mod difference_tests;
