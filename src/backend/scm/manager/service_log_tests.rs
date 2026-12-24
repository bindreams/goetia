//! The logs of a service around a start, in a `%ProgramData%` of the test's own.

use std::fs;
use std::io::Write as _;

use tempfile::TempDir;

use super::*;
use crate::backend::scm::default_log::path_in;
use crate::backend::scm::folder::logs_folder;
use crate::backend::scm::test_support::{blob_of, spent, unbounded};
use crate::error::Error;
use crate::manager::{Excerpt, LogPlace, NoLog};
use crate::spec::{DaemonFields, DaemonSpec, Protocol, ServiceFields, ServiceSpec};
use crate::testing::service_fields;

/// A `%ProgramData%` whose default log of `frpc`, the second value, holds a line of an earlier run.
fn program_data() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let logs = logs_folder(dir.path());
    fs::create_dir_all(&logs).unwrap();
    let log = path_in(&logs, "frpc");
    fs::write(&log, "an earlier run\r\n").unwrap();
    (dir, log)
}

/// The metadata of the `protocol: plain` service `frpc` with this `logs:`.
fn logging_to(logs: Option<&Path>) -> Blob {
    let blob = blob_of(Protocol::Plain);
    let fields = service_fields(blob.spec);
    let spec = ServiceSpec::new(ServiceFields {
        common: DaemonFields {
            logs: logs.map(Path::to_path_buf),
            ..fields.common
        },
        ..fields
    });
    Blob {
        spec: DaemonSpec::from(spec.unwrap()),
        ..blob
    }
}

fn append(log: &Path, line: &str) {
    let mut file = fs::OpenOptions::new().append(true).create(true).open(log).unwrap();
    writeln!(file, "{line}").unwrap();
}

/// What is shown: a place and its lines each.
#[track_caller]
fn shown(tail: LogTail) -> Vec<(PathBuf, Vec<String>)> {
    let lines = |lines: Vec<crate::manager::Line>| {
        lines
            .into_iter()
            .map(|line| String::from_utf8(line.bytes).unwrap())
            .collect()
    };
    tail.0
        .into_iter()
        .map(|excerpt| match excerpt {
            Excerpt::File {
                path,
                lines: gained,
                emptied: false,
            } => (path, lines(gained)),
            other => panic!("expected the lines of a file: {other:?}"),
        })
        .collect()
}

/// The daemon's log is the one the shim writes: the default log where `logs:` is unset or spells it, else the file
/// `logs:` names, with the default log beside it only where the shim fell back on it.
#[skuld::test]
fn the_logs_shown_are_those_the_shim_wrote() {
    let line = |text: &str| vec![text.to_string()];
    for fell_back in [false, true] {
        let (dir, default) = program_data();
        let own = dir.path().join("own.log");
        for (logs, expected) in [
            (None, vec![(default.clone(), line("to the default"))]),
            (Some(&default), vec![(default.clone(), line("to the default"))]),
            (
                Some(&own),
                if fell_back {
                    vec![(own.clone(), vec![]), (default.clone(), line("to the default"))]
                } else {
                    vec![(own.clone(), line("to its own"))]
                },
            ),
        ] {
            let mark = LogMark::of_service(
                "frpc",
                Some(&logging_to(logs.map(PathBuf::as_path))),
                Ok(dir.path().to_path_buf()),
                unbounded(),
            );
            if logs == Some(&own) && !fell_back {
                append(&own, "to its own");
            } else {
                append(&default, "to the default");
            }

            assert_eq!(
                shown(mark.since(unbounded())),
                expected,
                "logs: {logs:?}, fell back: {fell_back}"
            );
        }
    }
}

/// A default log that gained nothing is shown where it is the daemon's only log, and says so.
#[skuld::test]
fn a_daemons_log_that_gained_nothing_is_still_shown() {
    let (dir, default) = program_data();

    let mark = LogMark::of_service(
        "frpc",
        Some(&logging_to(None)),
        Ok(dir.path().to_path_buf()),
        unbounded(),
    );

    assert_eq!(shown(mark.since(unbounded())), [(default, vec![])]);
}

/// Metadata that does not decode leaves the default log, where a shim says that it does not. It does not say
/// `protocol: native`, whatever the service's image is.
#[skuld::test]
fn a_service_whose_metadata_does_not_decode_shows_the_default_log() {
    let (dir, default) = program_data();

    let mark = LogMark::of_service("frpc", None, Ok(dir.path().to_path_buf()), unbounded());
    append(&default, "cannot decode");

    assert_eq!(
        shown(mark.since(unbounded())),
        [(default, vec!["cannot decode".to_string()])]
    );
}

/// The default log beside the daemon's own is left out where it says nothing, and that it was emptied is something.
#[skuld::test]
fn a_default_log_emptied_during_the_start_is_shown_beside_the_daemons_own() {
    let (dir, default) = program_data();
    let own = dir.path().join("own.log");
    let mark = LogMark::of_service(
        "frpc",
        Some(&logging_to(Some(&own))),
        Ok(dir.path().to_path_buf()),
        unbounded(),
    );

    fs::write(&default, "").unwrap();

    let shown = mark.since(unbounded()).0;
    let [
        Excerpt::File { emptied: false, .. },
        Excerpt::File {
            path,
            lines,
            emptied: true,
        },
    ] = shown.as_slice()
    else {
        panic!("{shown:?}");
    };
    assert_eq!((path, lines.len()), (&default, 0));
}

/// A log that was moved away and made again is another file, however long it is by the time it is read.
#[skuld::test]
fn a_log_replaced_during_the_start_is_shown_from_its_beginning() {
    let (dir, default) = program_data();
    let own = dir.path().join("own.log");
    fs::write(&own, "an earlier run\r\n").unwrap();
    let mark = LogMark::of_service(
        "frpc",
        Some(&logging_to(Some(&own))),
        Ok(dir.path().to_path_buf()),
        unbounded(),
    );
    for log in [&own, &default] {
        fs::rename(log, log.with_extension("old")).unwrap();
        fs::write(log, "the reason of this run\r\nand more\r\n").unwrap();
    }

    let shown = mark.since(unbounded()).0;

    assert_eq!(shown.len(), 2, "{shown:?}");
    for (excerpt, log) in shown.iter().zip([&own, &default]) {
        let Excerpt::File {
            path,
            lines,
            emptied: true,
        } = excerpt
        else {
            panic!("{excerpt:?}");
        };
        let lines: Vec<_> = lines.iter().map(|line| String::from_utf8_lossy(&line.bytes)).collect();
        assert_eq!(
            (path, &lines[..]),
            (log, &["the reason of this run".into(), "and more".into()][..])
        );
    }
}

/// Where `%ProgramData%` cannot be located the default log is told as unread, after the daemon's own.
#[skuld::test]
fn a_default_log_that_cannot_be_located_is_unread() {
    let dir = tempfile::tempdir().unwrap();
    let own = dir.path().join("own.log");
    for logs in [None, Some(own.as_path())] {
        let mark = LogMark::of_service(
            "frpc",
            Some(&logging_to(logs)),
            Err(Error::blob("not located")),
            unbounded(),
        );
        if logs.is_some() {
            append(&own, "to its own");
        }

        let mut tail = mark.since(unbounded());

        let Some(Excerpt::Unread {
            place: LogPlace::File(path),
            error,
        }) = tail.0.pop()
        else {
            panic!("expected the default log, unread: {tail:?}");
        };
        assert_eq!(path, Path::new(r"%ProgramData%\Goetia\logs\frpc.log"));
        assert!(error.report().to_string().contains("not located"), "{error:?}");
        assert_eq!(shown(tail).len(), logs.iter().count());
    }
}

/// A `logs:` on a share that does not answer uses up the time of the start. The default log is still read: it is where
/// the shim, which cannot open the other either, says so.
#[skuld::test]
fn a_daemons_log_that_is_not_read_in_time_leaves_the_default_log() {
    let (dir, default) = program_data();
    let own = dir.path().join("own.log");
    for (marked, read) in [(spent(), spent()), (unbounded(), spent())] {
        let mark = LogMark::of_service(
            "frpc",
            Some(&logging_to(Some(&own))),
            Ok(dir.path().to_path_buf()),
            marked,
        );
        append(&own, "to its own");
        append(&default, "fell back");

        let mut tail = mark.since(read);

        let Excerpt::Unread { place, error } = tail.0.remove(0) else {
            panic!("the daemon's own log was read, with {tail:?}");
        };
        assert_eq!(place, LogPlace::File(own.clone()));
        assert!(
            matches!(&*error, Error::RawOs { os } if os.kind() == std::io::ErrorKind::TimedOut),
            "{error:?}"
        );
        assert_eq!(shown(tail), [(default.clone(), vec!["fell back".to_string()])]);
    }
}

/// `protocol: native`: goetia is not between the service and SCM.
#[skuld::test]
fn a_native_service_has_no_log() {
    let program_data = Err(Error::blob("not asked for"));
    let shown = LogMark::of_service("frpc", Some(&blob_of(Protocol::Native)), program_data, unbounded())
        .since(unbounded())
        .0;

    assert!(
        matches!(shown.as_slice(), [Excerpt::NoLog(NoLog::NativeService { id })] if id == "frpc"),
        "{shown:?}"
    );
}
