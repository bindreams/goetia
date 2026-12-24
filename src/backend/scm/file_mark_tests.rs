//! The tail of a log file, on real files in temporary directories.

use std::fs;
use std::io::Write as _;
use std::sync::mpsc;
use std::time::Duration;

use tempfile::TempDir;

use super::*;
use crate::backend::standby::test_hook;

#[cfg(windows)]
use crate::backend::scm::default_log::open_for_reading as open;

/// The plain open; what the Windows backend's refuses is tested beside it.
#[cfg(unix)]
fn open(path: &Path) -> io::Result<Option<LogFile<(u64, u64)>>> {
    use std::os::unix::fs::MetadataExt as _;

    match File::open(path) {
        Ok(file) => {
            let metadata = file.metadata()?;
            let id = (metadata.dev(), metadata.ino());
            Ok(Some(LogFile { file, id }))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// A log that holds `before`, and the directory it is in.
fn log_holding(before: &[u8]) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.log");
    fs::write(&path, before).unwrap();
    (dir, path)
}

/// The lines of `since`, and whether the file was found emptied.
#[track_caller]
fn lines_of(excerpt: Excerpt) -> (Vec<Line>, bool) {
    match excerpt {
        Excerpt::File { lines, emptied, .. } => (lines, emptied),
        other => panic!("expected lines: {other:?}"),
    }
}

/// What a log that holds `before` at the mark shows once `added` is appended.
#[track_caller]
fn gained(before: &[u8], added: &[u8]) -> Vec<String> {
    let (_dir, path) = log_holding(before);
    let mark = FileMark::measure(path.clone(), open);
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(added)
        .unwrap();
    let (lines, emptied) = lines_of(mark.since());
    assert!(!emptied);
    lines
        .into_iter()
        .map(|line| {
            assert_eq!(line.cut, None);
            String::from_utf8(line.bytes).unwrap()
        })
        .collect()
}

#[skuld::test]
fn only_what_the_start_added_is_shown() {
    assert_eq!(gained(b"old\nolder\n", b"new\nnewer\n"), ["new", "newer"]);
    assert_eq!(gained(b"an old line's start, ", b"its end\nnew\n"), ["its end", "new"]);
}

#[skuld::test]
fn the_last_ten_lines_are_shown_in_order() {
    let added: String = (1..=25).map(|n| format!("line {n}\n")).collect();
    let expected: Vec<String> = (16..=25).map(|n| format!("line {n}")).collect();
    assert_eq!(gained(b"old\n", added.as_bytes()), expected);
}

/// The lines are found across the blocks the file is read in.
#[skuld::test]
fn long_and_empty_lines_are_told_apart_across_blocks() {
    let line = "x".repeat(4000);
    let added = format!("\n{line}\n\n{line}\n{line}\n");
    assert_eq!(gained(b"", added.as_bytes()), ["", &line, "", &line, &line]);
}

#[skuld::test]
fn a_last_line_without_newline_is_shown() {
    assert_eq!(gained(b"", b"one\ntwo"), ["one", "two"]);
}

#[skuld::test]
fn a_crlf_is_a_line_end_and_any_other_cr_is_text() {
    assert_eq!(gained(b"", b"one\r\ntw\ro\r\nthree\r"), ["one", "tw\ro", "three\r"]);
}

#[skuld::test]
fn a_file_that_gained_nothing_shows_no_line() {
    assert_eq!(gained(b"old\n", b""), [""; 0]);
}

#[skuld::test]
fn a_file_that_is_not_there_gained_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mark = FileMark::measure(dir.path().join("x.log"), open);
    assert_eq!(lines_of(mark.since()), (vec![], false));
}

#[skuld::test]
fn a_file_made_during_the_start_is_shown_from_its_beginning() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.log");
    let mark = FileMark::measure(path.clone(), open);
    fs::write(&path, "new\n").unwrap();
    assert_eq!(lines_of(mark.since()), (vec![Line::new(b"new".to_vec(), 3)], false));
}

#[skuld::test]
fn a_file_shorter_than_its_mark_is_read_from_its_beginning() {
    let (_dir, path) = log_holding(b"old\nolder\n");
    let mark = FileMark::measure(path.clone(), open);
    fs::write(&path, "new\n").unwrap();
    assert_eq!(lines_of(mark.since()), (vec![Line::new(b"new".to_vec(), 3)], true));
}

/// A rotation moves the log away and makes another. Its length says nothing: the new one can have reached the mark.
#[skuld::test]
fn a_file_that_replaced_the_marked_one_is_read_from_its_beginning() {
    let line = |text: &str| Line::new(text.as_bytes().to_vec(), text.len() as u64);
    for (what, before, after, expected) in [
        (
            "longer",
            "old\nolder\n",
            "new\nnewer\nnewest\n",
            vec![line("new"), line("newer"), line("newest")],
        ),
        (
            "as long",
            "old\nolder\n",
            "new\nnewer\n",
            vec![line("new"), line("newer")],
        ),
        ("shorter", "old\nolder\n", "new\n", vec![line("new")]),
        ("empty at the mark", "", "new\n", vec![line("new")]),
    ] {
        let (_dir, path) = log_holding(before.as_bytes());
        let mark = FileMark::measure(path.clone(), open);
        fs::rename(&path, path.with_extension("old")).unwrap();
        fs::write(&path, after).unwrap();

        assert_eq!(lines_of(mark.since()), (expected, true), "{what}");
    }
}

#[skuld::test]
fn a_file_removed_since_the_mark_gained_nothing_and_is_said_to_be_emptied() {
    for before in ["old\n", ""] {
        let (_dir, path) = log_holding(before.as_bytes());
        let mark = FileMark::measure(path.clone(), open);
        fs::remove_file(&path).unwrap();

        assert_eq!(lines_of(mark.since()), (vec![], true), "{before:?}");
    }
}

/// The CR of a long line's end is neither shown nor counted.
#[skuld::test]
fn a_long_line_is_cut() {
    for end in ["\n", "\r\n", ""] {
        let (_dir, path) = log_holding(b"");
        let mark = FileMark::measure(path.clone(), open);
        fs::write(&path, format!("{}{end}", "x".repeat(10_000))).unwrap();
        let (lines, _) = lines_of(mark.since());
        assert_eq!(
            lines,
            [Line {
                bytes: vec![b'x'; 4096],
                cut: Some(5904)
            }],
            "{end:?}"
        );
    }
}

/// A character the cut would split is left out whole and counted. Bytes that are no character are kept as they are.
#[skuld::test]
fn a_long_line_is_cut_between_characters() {
    let after = |bytes: usize, text: &str| [&vec![b'x'; bytes], text.as_bytes(), b"end"].concat();
    for (what, line, kept) in [
        ("two bytes, one over", after(4095, "\u{44f}"), 4095),
        ("three bytes, two over", after(4095, "\u{20ac}"), 4095),
        ("three bytes, one over", after(4094, "\u{20ac}"), 4094),
        ("four bytes, one over", after(4093, "\u{1f600}"), 4093),
        ("a character that ends there", after(4094, "\u{44f}"), 4096),
        (
            "a byte that starts nothing",
            [&vec![b'x'; 4095][..], b"\xffend"].concat(),
            4096,
        ),
        (
            "bytes that continue nothing",
            [&vec![b'x'; 4092][..], b"\x80\x80\x80\x80end"].concat(),
            4096,
        ),
    ] {
        let (_dir, path) = log_holding(b"");
        let mark = FileMark::measure(path.clone(), open);
        fs::write(&path, &line).unwrap();

        let (lines, _) = lines_of(mark.since());

        assert_eq!(lines[0].bytes, line[..kept], "{what}");
        assert_eq!(lines[0].cut, Some((line.len() - kept) as u64), "{what}");
    }
}

/// Whichever of the two reads fails, the excerpt says so; the start's own error is not touched.
#[skuld::test]
fn a_file_that_cannot_be_opened_is_unread() {
    fn refused<Id>(_: &Path) -> io::Result<Option<LogFile<Id>>> {
        Err(io::Error::other("refused"))
    }
    let (_dir, path) = log_holding(b"old\n");
    let at_the_mark = FileMark::measure(path.clone(), refused);
    let after = FileMark {
        open: refused,
        ..FileMark::measure(path.clone(), open)
    };
    for mark in [at_the_mark, after] {
        match mark.since() {
            Excerpt::Unread { place, error } => {
                assert_eq!(place, LogPlace::File(path.clone()));
                assert_eq!(error.report().to_string(), "refused");
            }
            other => panic!("expected an unread place: {other:?}"),
        }
    }
}

/// A read that does not answer, as an open on a network share that is gone, is given up at the deadline. The test ends
/// it.
#[skuld::test]
fn a_read_that_does_not_answer_is_left_at_the_deadline() {
    let (release, held) = mpsc::channel::<()>();
    let deadline = Budget::Bounded(Duration::from_millis(50)).start();

    let ended = within(deadline, move || {
        _ = held.recv();
        Ok(())
    });

    assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::TimedOut);
    drop(release);
}

#[skuld::test]
fn a_read_is_not_begun_after_the_deadline() {
    let ended = within(Budget::Immediate.start(), || -> io::Result<()> { panic!("read") });

    assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::TimedOut);
}

/// With no bound the caller waits itself, so the read needs no thread.
#[skuld::test]
fn a_read_within_its_time_gives_its_answer() {
    let hour = Budget::Bounded(Duration::from_secs(3600));
    for budget in [hour, Budget::Unbounded] {
        assert_eq!(within(budget.start(), || Ok(7)).unwrap(), 7, "{budget:?}");
        let refused = within(budget.start(), || Err::<(), _>(io::ErrorKind::PermissionDenied.into()));
        assert_eq!(
            refused.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied,
            "{budget:?}"
        );
    }

    let _none = test_hook::threads(0);
    assert_eq!(within(Budget::Unbounded.start(), || Ok(7)).unwrap(), 7);
    let refused = within(hour.start(), || Ok(7)).unwrap_err();
    assert!(refused.to_string().contains("no thread may be made"), "{refused}");
}

#[skuld::test]
fn a_read_that_dies_is_an_error() {
    let ended = within(
        Budget::Bounded(Duration::from_secs(3600)).start(),
        || -> io::Result<()> { std::panic::resume_unwind(Box::new(())) },
    );

    assert!(ended.unwrap_err().to_string().contains("without an answer"));
}

/// Each read has its own chance to run out, and either leaves the log unread.
#[skuld::test]
fn a_file_not_read_in_time_is_unread() {
    let (spent, hour) = (
        Budget::Immediate.start(),
        Budget::Bounded(Duration::from_secs(3600)).start(),
    );
    for (mark, read, in_time) in [(hour, hour, true), (spent, hour, false), (hour, spent, false)] {
        let (_dir, path) = log_holding(b"old\n");
        let marked = FileMark::measure_within(mark, path.clone(), open);
        fs::write(&path, "old\nnew\n").unwrap();

        let excerpt = marked.since_within(read);

        let ran_out = matches!(&excerpt, Excerpt::Unread { place, error }
            if *place == LogPlace::File(path)
                && matches!(&**error, Error::RawOs { os } if os.kind() == io::ErrorKind::TimedOut));
        assert_eq!(ran_out, !in_time, "{excerpt:?}");
        if in_time {
            assert_eq!(lines_of(excerpt).0, [Line::new(b"new".to_vec(), 3)]);
        }
    }
}
