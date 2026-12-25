use super::*;
use crate::error::StartAccount;

#[skuld::test]
fn a_line_of_the_longest_length_is_whole() {
    let whole = vec![b'x'; 4096];
    let line = Line::new(whole.clone(), 4096);
    assert_eq!((line.bytes, line.cut), (whole, None));
}

fn not_started() -> Error {
    Error::NotStarted {
        id: "x".to_string(),
        account: StartAccount::Manager(Box::new(Error::RawOs {
            os: std::io::Error::other("it exited at once"),
        })),
    }
}

/// The words a backend adds around a start that did not start do not hide it.
#[skuld::test]
fn a_start_that_did_not_start_carries_the_log() {
    let in_other_words = Error::Step {
        what: "start".to_string(),
        hints: Vec::new(),
        source: Box::new(not_started()),
    };
    for failed in [not_started(), in_other_words] {
        let said = failed.report().to_string();
        let no_log = Excerpt::NoLog(NoLog::NativeService { id: "x".to_string() });

        let failed = with_log(failed, || LogTail(vec![no_log]));

        assert_eq!(failed.log_tail().map(|log| log.0.len()), Some(1), "{failed:?}");
        assert_eq!(failed.report().to_string(), said);
    }
}

#[skuld::test]
fn a_start_that_failed_in_another_way_has_no_log_read() {
    let failed = with_log(Error::NotRunning { id: "x".to_string() }, || panic!("read"));

    assert!(matches!(failed, Error::NotRunning { .. }), "{failed:?}");
}
