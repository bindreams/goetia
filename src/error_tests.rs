use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use std::error::Error as _;

use super::{
    AccountFault, AccountKey, BoxError, Error, Finding, FolderRole, KillProgress, LaunchEnd, LogRefusal, Occupant,
    OwnFolderFound, OwnFolderKind, OwnFolderRemedy, PromptAbsence, PutBackFound, RefusalCode, RunReading, SharedError,
    StartAccount, StartDoubt, VersionReading,
};
use crate::backend::scm::shim::acl::{CHANGE_PERMISSIONS_OF, OWN};
use crate::manager::{Exit, LogTail};
use crate::spec::DaemonKind;

#[skuld::test]
fn indeterminate_errors_are_exactly_the_in_doubt_ones() {
    let id = || "x".to_string();
    let in_doubt = [
        Error::Undetermined {
            id: id(),
            reason: Box::new(os("read", "/p", "x")),
            recovery: String::new().into(),
        },
        Error::WaitTimeout {
            id: id(),
            awaited: "running",
            waited: Duration::ZERO,
            note: String::new(),
            hints: Vec::new(),
        },
        Error::ProcessWaitTimeout {
            id: id(),
            pid: 1,
            waited: Duration::ZERO,
            terminate_failed: None,
            note: String::new(),
            hints: Vec::new(),
        },
        Error::Unestablished {
            id: id(),
            refused: Box::new(not_installed()),
        },
        Error::RequestInDoubt {
            request: String::new(),
            reached: false,
            note: None,
            hints: Vec::new(),
            source: std::io::Error::other("x").into(),
        },
        Error::LoadedJobInDoubt {
            id: id(),
            restore_failed: None,
        },
        Error::LoadedStateInDoubt {
            id: id(),
            read_failed: Box::new(not_installed()),
            restore_failed: None,
        },
        Error::StaleJobBootedOut {
            id: id(),
            path: PathBuf::new(),
            found: Occupant::File,
        },
        Error::StartUnconfirmed {
            id: id(),
            doubt: StartDoubt::NoState,
        },
        Error::StopUnconfirmed {
            id: id(),
            shown: String::new(),
            hints: Vec::new(),
        },
        Error::KillUnconfirmed {
            pid: 1,
            progress: KillProgress::Signalled,
            source: Box::new(not_installed()),
        },
        Error::RunStateUnknown { id: id() },
        Error::RunUnrecorded {
            id: id(),
            reason: "because".to_string(),
            hints: Vec::new(),
            source: None,
        },
    ];
    for e in &in_doubt {
        assert!(e.is_indeterminate(), "{e:?}");
    }

    let settled = [
        Error::Os {
            what: String::new(),
            path: None,
            source: std::io::Error::other("x").into(),
        },
        Error::EnvFile {
            path: PathBuf::new(),
            line: 1,
            message: String::new(),
        },
        Error::Interpolate {
            path: String::new(),
            message: String::new(),
        },
        Error::Yaml(yaml_serde::from_str::<yaml_serde::Value>("a: [").unwrap_err()),
        Error::Invalid {
            daemon: id(),
            message: String::new(),
            hints: Vec::new(),
            source: None,
        },
        Error::blob(String::new()),
        Error::NotInstalled { id: id() },
        Error::Foreign {
            id: id(),
            recovery: crate::decide::foreign_recovery(""),
        },
        Error::NotRunning { id: id() },
        Error::NotATask { id: id() },
        Error::AlreadyRunning { id: id() },
        Error::StillRunning { id: id(), pid: 1 },
        Error::RetypeRunning {
            id: id(),
            old: crate::spec::DaemonKind::Task,
        },
        Error::MarkedForDeletion {
            id: id(),
            kept_by: crate::error::RecordHolder::Handle,
        },
        Error::AccountChangeRunning { id: id() },
        Error::AccountChangeHeld {
            id: id(),
            pin: PathBuf::new(),
        },
        Error::RunRecordsHeld {
            id: id(),
            pin: PathBuf::new(),
        },
        Error::RunRecordsTakenOver { id: id() },
        Error::StandinBlocked {
            id: id(),
            path: PathBuf::new(),
        },
        Error::KeptAlive {
            id: id(),
            run: RunReading::InFlight,
        },
        Error::RunNotStarted {
            id: id(),
            reason: String::new(),
        },
        Error::NoManager {
            evidence: String::new(),
        },
        Error::ElevationRequired { what: String::new() },
        Error::UnsupportedPlatform {
            platform: String::new(),
        },
        Error::Command {
            command: String::new(),
            status: exit_status(1),
            stderr: String::new(),
        },
        Error::Spawn {
            command: String::new(),
            source: std::io::Error::other("x").into(),
        },
        Error::no_account(AccountKey::Uid(1)),
        diagnosed(RefusalCode::Os(2), not_installed()),
        Error::StartJudgedWithoutBlob {
            id: "x".to_string(),
            judged_as: crate::spec::Protocol::Native,
            blob: Arc::new(Error::blob(String::new())),
            source: Box::new(not_installed()),
        },
        Error::AlreadyExists { path: PathBuf::new() },
        Error::ConcurrentChange { id: id(), path: None },
        Error::QuarantineStranded {
            id: id(),
            quarantine: PathBuf::new(),
            occupied: PathBuf::new(),
        },
        Error::AmbiguousInstall {
            id: id(),
            paths: [PathBuf::new(), PathBuf::new()],
        },
        Error::NotStarted {
            id: id(),
            account: StartAccount::Launch(LaunchEnd::CannotExecute {
                path: PathBuf::from("/opt/x"),
            }),
        },
        Error::LoadedJob {
            id: id(),
            kind: DaemonKind::Service,
        },
        Error::PasswordRequired {
            account: id(),
            kind: DaemonKind::Service,
            absence: PromptAbsence::NoPrompt,
        },
        Error::UnsupportedManager {
            client: VersionReading::Major(254),
            manager: VersionReading::Unreadable(String::new()),
        },
        Error::NotEnqueued {
            request: String::new(),
            diagnostic: None,
        },
        Error::IncompleteAnswer {
            command: String::new(),
            missing: Vec::new(),
        },
        Error::UnitNotLoaded { unit: id() },
        Error::Reservation {
            id: None,
            source: std::io::Error::other("x"),
        },
        Error::NotADirectory { path: PathBuf::new() },
        Error::DirectoryRefused {
            path: PathBuf::new(),
            why: String::new(),
            hints: Vec::new(),
        },
        Error::InstalledUnreadable {
            id: id(),
            source: Box::new(not_installed()),
        },
        Error::FolderUnsafe {
            path: PathBuf::new(),
            account: String::new(),
            right: OWN,
            role: Box::new(FolderRole::Shim),
        },
        Error::FolderNotAsMade {
            path: PathBuf::new(),
            found: Box::new(OwnFolderFound::NotAFolder),
        },
        Error::FolderNotAsJudged {
            path: PathBuf::new(),
            judged: PathBuf::new(),
        },
        Error::OwnFolderLink {
            path: PathBuf::new(),
            kind: OwnFolderKind::Runs,
        },
        Error::RecordsDirLink { path: PathBuf::new() },
        Error::TaskFolderKept {
            task: String::new(),
            folder: String::new(),
            source: Box::new(std::io::Error::other("x")),
        },
        Error::TaskContradiction {
            task: String::new(),
            update: true,
        },
        Error::ShimMarkerMissing { path: PathBuf::new() },
        Error::ShimNotEmbedded,
        Error::ShimHostMismatch {
            rendered: Box::new(crate::shim::HostCommand {
                exe: PathBuf::new(),
                args: vec![],
            }),
            provided: Box::new(crate::shim::HostCommand {
                exe: PathBuf::new(),
                args: vec![],
            }),
        },
        Error::SiblingShimMissing { path: PathBuf::new() },
        Error::ShimHostMissing { path: PathBuf::new() },
        Error::ShimMarkerVersion {
            path: PathBuf::new(),
            found: String::new(),
            expected: String::new(),
        },
        Error::InvalidPassword { variable: id() },
        Error::PutBackBlocked {
            path: PathBuf::new(),
            found: PutBackFound::Gone,
        },
    ];
    for e in &settled {
        assert!(!e.is_indeterminate(), "{e:?}");
    }
}

#[skuld::test]
fn a_start_judged_without_its_blob_is_indeterminate_when_the_failed_start_is() {
    let over = |source: Error| Error::StartJudgedWithoutBlob {
        id: "x".to_string(),
        judged_as: crate::spec::Protocol::Native,
        blob: Arc::new(Error::blob(String::new())),
        source: Box::new(source),
    };
    assert!(over(in_doubt()).is_indeterminate());
    assert!(!over(not_installed()).is_indeterminate());
}

/// The variants that set an error inside their words and wrap another are wrappers: classification and
/// `cause` read through them as through a `Step`, and `map_cause` keeps them around the result.
#[skuld::test]
fn the_wrappers_that_say_an_error_in_their_words_are_read_through_as_a_step_is() {
    type Wrap = fn(Error) -> Error;
    let wrappers: [(&str, Wrap); 6] = [
        ("StartJudgedWithoutBlob", |source| Error::StartJudgedWithoutBlob {
            id: "x".to_string(),
            judged_as: crate::spec::Protocol::Plain,
            blob: Arc::new(Error::blob("b")),
            source: Box::new(source),
        }),
        ("ProcessExitUnconfirmed", |source| Error::ProcessExitUnconfirmed {
            id: "x".to_string(),
            terminate_failed: Arc::new(std::io::Error::other("t")),
            source: Box::new(source),
        }),
        ("ProcessNotHeld", |source| Error::ProcessNotHeld {
            id: "x".to_string(),
            hold_failed: std::io::Error::other("o"),
            source: Box::new(source),
        }),
        ("ManagerUnreadAfterOpenRefused", |source| {
            Error::ManagerUnreadAfterOpenRefused {
                pid: 7,
                open_refused: std::io::Error::other("o"),
                source: Box::new(source),
            }
        }),
        ("OutputAlsoFailed", |source| Error::OutputAlsoFailed {
            id: "x".to_string(),
            shown: Box::new(Error::blob("s")),
            source: Box::new(source),
        }),
        ("WithLogTail", |source| Error::WithLogTail {
            log: LogTail::default(),
            failed: Box::new(source),
        }),
    ];
    for (name, over) in wrappers {
        assert!(over(in_doubt()).is_indeterminate(), "{name}");
        assert!(!over(not_installed()).is_indeterminate(), "{name}");
        assert!(
            matches!(over(not_installed()).cause(), Error::NotInstalled { .. }),
            "{name}"
        );
        let mapped = over(not_installed()).map_cause(|_| in_doubt());
        assert!(
            mapped.is_indeterminate(),
            "{name}: the wrapper stays around the mapped cause"
        );
        assert!(!std::ptr::eq(mapped.cause(), &raw const mapped), "{name}");
    }
}

/// What a wrapper says inside its words and what it wraps are both found by the one search; a mentioned
/// error is not.
#[skuld::test]
fn the_search_finds_what_a_wrapper_says_in_its_words_and_what_it_wraps_but_not_what_it_mentions() {
    let named = |name: &'static str| move |e: &Error| matches!(e, Error::Blob { message, .. } if message == name);
    let blob = |message: &str| Error::blob(message.to_string());
    let judged = Error::StartJudgedWithoutBlob {
        id: "x".to_string(),
        judged_as: crate::spec::Protocol::Plain,
        blob: Arc::new(blob("said")),
        source: Box::new(blob("wrapped")),
    };
    let output = Error::OutputAlsoFailed {
        id: "x".to_string(),
        shown: Box::new(blob("said")),
        source: Box::new(blob("wrapped")),
    };
    for e in [&judged, &output] {
        assert!(finds_error(e, named("said")), "{e:?}");
        assert!(finds_error(e, named("wrapped")), "{e:?}");
    }
    let unconfirmed = Error::ProcessExitUnconfirmed {
        id: "x".to_string(),
        terminate_failed: Arc::new(std::io::Error::from_raw_os_error(6)),
        source: Box::new(os_code(5)),
    };
    assert!(finds_os_code(&unconfirmed, 5), "{unconfirmed:?}");
    assert!(!finds_os_code(&unconfirmed, 6), "{unconfirmed:?}");
    let unheld = Error::ProcessNotHeld {
        id: "x".to_string(),
        hold_failed: std::io::Error::from_raw_os_error(6),
        source: Box::new(os_code(5)),
    };
    assert!(finds_os_code(&unheld, 5) && finds_os_code(&unheld, 6), "{unheld:?}");
    let unread = Error::ManagerUnreadAfterOpenRefused {
        pid: 7,
        open_refused: std::io::Error::from_raw_os_error(6),
        source: Box::new(os_code(5)),
    };
    assert!(finds_os_code(&unread, 5), "{unread:?}");
    assert!(!finds_os_code(&unread, 6), "{unread:?}");
}

/// A run that ended without a recorded exit says why in `reason`, and a failed read of the record is its
/// `source`, told after it.
#[skuld::test]
fn an_unrecorded_run_says_its_reason_and_returns_the_failed_read_as_its_source() {
    let said = Error::RunUnrecorded {
        id: "x".to_string(),
        reason: "why".to_string(),
        hints: Vec::new(),
        source: None,
    };
    assert_eq!(said.to_string(), "the exit status of the run of `x` is not known: why");
    assert!(said.source().is_none());

    let read = Error::RunUnrecorded {
        id: "x".to_string(),
        reason: "its record could not be read".to_string(),
        hints: Vec::new(),
        source: Some(Box::new(Error::blob("unreadable"))),
    };
    assert_eq!(
        read.to_string(),
        "the exit status of the run of `x` is not known: its record could not be read"
    );
    assert_eq!(
        read.report().to_string(),
        "the exit status of the run of `x` is not known: its record could not be read: goetia's metadata cannot be used: unreadable"
    );
    assert!(read.is_indeterminate());
}

#[skuld::test]
fn a_failed_read_of_the_installed_host_is_indeterminate_when_the_read_is() {
    let over = |source: Error| Error::InstalledUnreadable {
        id: "x".to_string(),
        source: Box::new(source),
    };
    assert!(over(in_doubt()).is_indeterminate());
    assert!(!over(not_installed()).is_indeterminate());
    assert!(matches!(over(not_installed()).cause(), Error::NotInstalled { .. }));
}

/// A job launchd keeps alive, with a run in flight, is refused `--no-stop` with nothing changed: the message
/// says what happened, and what to do instead is the hint, which the report prints after it.
#[skuld::test]
fn a_kept_alive_job_says_what_to_do_instead_as_its_hint() {
    let refusal = Error::KeptAlive {
        id: "nightly".to_string(),
        run: RunReading::InFlight,
    };
    assert_eq!(
        hints(&refusal),
        ["Uninstall it without `--no-stop`, from a process outside the job"]
    );
    assert_eq!(
        refusal.report().to_string(),
        "`nightly` cannot be uninstalled with `--no-stop`: launchd keeps its job alive, and it has a run in flight. \
         Nothing was changed. Uninstall it without `--no-stop`, from a process outside the job"
    );
    assert!(!refusal.is_indeterminate());
}

#[skuld::test]
fn an_unreadable_service_image_is_indeterminate_when_the_read_is_and_its_advice_is_its_hint() {
    let over = |source: Error| Error::ServiceImageUnreadable {
        name: "x".to_string(),
        source: Box::new(source),
    };
    assert!(over(in_doubt()).is_indeterminate());
    assert!(!over(not_installed()).is_indeterminate());
    assert_eq!(
        hints(&over(not_installed())),
        [
            "An administrator must make each named service's registry key readable, or let SCM query it \
             (`SERVICE_QUERY_CONFIG`)"
        ]
    );
    assert_eq!(
        over(not_installed())
            .report()
            .to_string()
            .matches("administrator")
            .count(),
        1
    );
}

/// The refusal of a stop for want of a readable stop action, as the stop builds it (over a kept failure), is as
/// indeterminate as the failure under it. The kept error ends every walk, so the refusal is no wrapper: it is its
/// own `cause`, and `map_cause` hands it whole to the mapper.
#[skuld::test]
fn an_unreadable_stop_action_is_as_indeterminate_as_the_kept_failure_and_is_its_own_cause() {
    let over = |source: Error| Error::StopActionUnreadable {
        id: "x".to_string(),
        source: Box::new(Error::kept(&Arc::new(source))),
    };
    assert!(!over(Error::blob("bad")).is_indeterminate());
    assert!(over(in_doubt()).is_indeterminate());

    let refusal = over(not_installed());
    assert!(
        matches!(refusal.cause(), Error::StopActionUnreadable { .. }),
        "{refusal:?}"
    );
    assert!(!refusal.wraps_unreadable_host());
    let mapped = refusal.map_cause(|leaf| {
        assert!(matches!(leaf, Error::StopActionUnreadable { .. }), "{leaf:?}");
        in_doubt()
    });
    assert!(matches!(mapped, Error::WaitTimeout { .. }), "{mapped:?}");
}

/// A hint is held in one form however it was written, so that a writer has one rule for its period.
#[skuld::test]
fn a_hint_is_held_without_its_closing_period() {
    for (given, held) in [
        ("Mend it", "Mend it"),
        ("Mend it.", "Mend it"),
        ("Mend it. Then try again.", "Mend it. Then try again"),
        ("Mend it (all of it).", "Mend it (all of it)"),
    ] {
        assert_eq!(super::Hint::new(given).to_string(), held);
        assert_eq!(super::Hint::new(given.to_string()).to_string(), held, "owned");
        assert_eq!(super::Hint::from(given), super::Hint::new(held));
    }
}

/// The hints of `e`, as they are printed.
pub(crate) fn hints(e: &Error) -> Vec<String> {
    e.hints().iter().map(ToString::to_string).collect()
}

#[cfg(unix)]
pub(crate) fn exit_status(code: i32) -> std::process::ExitStatus {
    std::os::unix::process::ExitStatusExt::from_raw(code << 8)
}

#[cfg(windows)]
pub(crate) fn exit_status(code: i32) -> std::process::ExitStatus {
    std::os::windows::process::ExitStatusExt::from_raw(code as u32)
}

pub(crate) fn os(what: &str, path: &str, cause: &str) -> Error {
    Error::Os {
        what: what.to_string(),
        path: Some(PathBuf::from(path)),
        source: std::io::Error::other(cause.to_string()).into(),
    }
}

/// Whether [`find`](crate::error::find) reaches an [`io::Error`](std::io::Error) of OS code `code` in `e`.
pub(crate) fn finds_os_code(e: &(dyn std::error::Error + 'static), code: i32) -> bool {
    crate::error::find(e, &|e| {
        e.downcast_ref::<std::io::Error>()
            .filter(|io| io.raw_os_error() == Some(code))
    })
    .is_some()
}

/// Whether [`find`](crate::error::find) reaches a goetia error that satisfies `is` in `e`.
pub(crate) fn finds_error(e: &(dyn std::error::Error + 'static), is: impl Fn(&Error) -> bool) -> bool {
    crate::error::find(e, &|e| e.downcast_ref::<Error>().filter(|e| is(e))).is_some()
}

pub(crate) fn not_installed() -> Error {
    Error::NotInstalled { id: "x".to_string() }
}

fn in_doubt() -> Error {
    Error::WaitTimeout {
        id: "x".to_string(),
        awaited: "running",
        waited: Duration::ZERO,
        note: String::new(),
        hints: Vec::new(),
    }
}

#[skuld::test]
fn report_joins_the_chain_once() {
    assert_eq!(
        os("read", "/a/b", "boom").report().to_string(),
        "failed to read /a/b: boom"
    );
}

#[skuld::test]
fn report_joins_each_level_of_a_step() {
    let e = Error::Step {
        what: "regenerate `x`".to_string(),
        hints: Vec::new(),
        source: Box::new(os("read", "/a", "boom")),
    };
    assert_eq!(e.report().to_string(), "regenerate `x`: failed to read /a: boom");
}

#[skuld::test]
fn report_prints_both_halves() {
    let e = Error::Both {
        first: Box::new(os("remove", "/a", "boom")),
        then: Box::new(not_installed()),
    };
    assert_eq!(
        e.report().to_string(),
        "failed to remove /a: boom; then: `x` is not installed"
    );
}

#[skuld::test]
fn both_all_folds_in_order() {
    assert!(Error::both_all([]).is_none());

    let one = Error::both_all([os("remove", "/a", "boom")]).unwrap();
    assert!(matches!(one, Error::Os { .. }), "{one:?}");

    let three = Error::both_all([
        os("remove", "/a", "one"),
        os("remove", "/b", "two"),
        os("remove", "/c", "three"),
    ])
    .unwrap();
    assert_eq!(
        three.report().to_string(),
        "failed to remove /a: one; then: failed to remove /b: two; then: failed to remove /c: three"
    );
}

#[skuld::test]
fn a_shim_lock_owned_by_another_account_names_it() {
    let e = Error::ShimLockForeign {
        account: r"EVE\eve".to_string(),
    };
    assert_eq!(
        e.report().to_string(),
        "the install lock `Global\\goetia-shim` is owned by EVE\\eve, which goetia does not trust. End that account's \
         processes that have the lock open"
    );
    assert!(std::error::Error::source(&e).is_none());
    assert!(!e.is_indeterminate());
}

/// A lock that denied a token with Administrators enabled says only that, names the owner when it
/// could be read, lists the causes it cannot tell apart, and tells the user to end processes only
/// for the case that the lock is someone else's. It says nothing of trust: the caller never learned
/// who the owner is, or that they are untrusted.
#[skuld::test]
fn a_shim_lock_that_denied_administrators_says_so_and_names_the_owner_when_read() {
    let readable = Error::ShimLockDenied {
        owner: Some(r"EVE\eve".to_string()),
    };
    assert_eq!(
        readable.report().to_string(),
        "the install lock `Global\\goetia-shim`, owned by EVE\\eve, could not be opened, although goetia has \
         Administrator rights: the lock's permissions, or this process's integrity level or privileges, refuse it. If \
         the lock is someone else's, end the processes that have it open"
    );

    let unreadable = Error::ShimLockDenied { owner: None };
    assert_eq!(
        unreadable.report().to_string(),
        "the install lock `Global\\goetia-shim` could not be opened, although goetia has Administrator rights: the \
         lock's permissions, or this process's integrity level or privileges, refuse it. Its owner could not be read. \
         If the lock is someone else's, end the processes that have it open"
    );

    for e in [&readable, &unreadable] {
        assert!(std::error::Error::source(e).is_none());
        assert!(!e.is_indeterminate());
        assert!(!e.to_string().contains("trust"), "{e}");
    }
}

#[skuld::test]
fn report_prints_a_both_under_a_step_once() {
    let e = Error::Step {
        what: "uninstall".to_string(),
        hints: Vec::new(),
        source: Box::new(Error::Both {
            first: Box::new(os("remove", "/a", "boom")),
            then: Box::new(os("reload", "/b", "bang")),
        }),
    };
    let text = e.report().to_string();
    assert_eq!(
        text,
        "uninstall: failed to remove /a: boom; then: failed to reload /b: bang"
    );
    assert_eq!(text.matches("boom").count(), 1, "{text}");
}

#[skuld::test]
fn report_prints_an_in_doubt_restore_failure_once() {
    let e = Error::LoadedJobInDoubt {
        id: "x".to_string(),
        restore_failed: Some(Box::new(os("write", "/p", "disk full"))),
    };
    let text = e.report().to_string();
    assert_eq!(text.matches("disk full").count(), 1, "{text}");
    assert!(
        text.contains(": failed to write /p: disk full. Check what is on disk first"),
        "{text}"
    );
    assert_eq!(e.to_string().matches("disk full").count(), 0);
}

#[skuld::test]
fn cause_reads_through_step() {
    let e = Error::Step {
        what: "a".to_string(),
        hints: Vec::new(),
        source: Box::new(Error::Step {
            what: "b".to_string(),
            hints: Vec::new(),
            source: Box::new(not_installed()),
        }),
    };
    assert!(matches!(e.cause(), Error::NotInstalled { .. }), "{:?}", e.cause());
    assert!(matches!(not_installed().cause(), Error::NotInstalled { .. }));
}

fn step(what: &str, source: Error) -> Error {
    Error::Step {
        what: what.to_string(),
        hints: Vec::new(),
        source: Box::new(source),
    }
}

fn start_as_managed(source: Error) -> Error {
    Error::StartJudgedWithoutBlob {
        id: "x".to_string(),
        judged_as: crate::spec::Protocol::Native,
        blob: Arc::new(Error::blob("corrupt")),
        source: Box::new(source),
    }
}

/// A start judged as managed is its failed start, as `is_indeterminate` already reads it.
#[skuld::test]
fn cause_reads_through_a_start_judged_as_managed() {
    let e = step("start", start_as_managed(step("wait", in_doubt())));
    assert!(matches!(e.cause(), Error::WaitTimeout { .. }), "{:?}", e.cause());
}

#[skuld::test]
fn map_cause_replaces_the_cause_and_keeps_every_wrapper() {
    let e = step("start", start_as_managed(step("wait", in_doubt())));

    let mapped = e.map_cause(|leaf| {
        assert!(matches!(leaf, Error::WaitTimeout { .. }), "{leaf:?}");
        not_installed()
    });

    assert!(matches!(mapped.cause(), Error::NotInstalled { .. }), "{mapped:?}");
    assert_eq!(
        mapped.report().to_string(),
        "start: its spec blob could not be read, so the start was judged as a `protocol: native` service's (goetia's \
         metadata cannot be used: corrupt): wait: `x` is not installed"
    );
}

/// `Both` has two causes, so it is a cause itself: neither walk goes into it.
#[skuld::test]
fn neither_walk_goes_into_a_both() {
    let both = || Error::Both {
        first: Box::new(in_doubt()),
        then: Box::new(not_installed()),
    };
    assert!(matches!(both().cause(), Error::Both { .. }));
    let mapped = both().map_cause(|leaf| {
        assert!(matches!(leaf, Error::Both { .. }), "{leaf:?}");
        not_installed()
    });
    assert!(matches!(mapped, Error::NotInstalled { .. }), "{mapped:?}");
}

/// An error a snapshot kept is handed out as it was: the same text, source, hints and class.
#[skuld::test]
fn a_kept_error_reads_as_the_error_it_keeps() {
    let kept = Arc::new(Error::blob_from("invalid blob JSON", std::io::Error::other("EOF")));
    let owned = Error::Kept(Arc::clone(&kept));

    assert!(std::error::Error::source(&owned).is_some(), "{owned:?}");
    assert_eq!(
        owned.report().to_string(),
        "goetia's metadata cannot be used: invalid blob JSON: EOF"
    );
    assert_eq!(owned.report().to_string(), kept.report().to_string());
    assert_eq!(owned.hints(), kept.hints());
    assert_eq!(owned.is_indeterminate(), kept.is_indeterminate());

    let undetermined = Error::Kept(Arc::new(undetermined("re-run as root")));
    assert_eq!(hints(&undetermined), ["re-run as root"]);
    assert!(undetermined.is_indeterminate());
}

/// The errors written into a variant's own `Display` are exactly those `pieces` names, so
/// `report` can collect their remedies.
#[skuld::test]
fn pieces_name_the_errors_a_variant_writes_into_its_own_text() {
    let inner = || undetermined("re-run as root");
    let loaded = Error::LoadedStateInDoubt {
        id: id(),
        read_failed: Box::new(inner()),
        restore_failed: None,
    };
    fn embedded(e: &Error) -> Option<&Error> {
        e.pieces()?
            .errors()
            .find_map(|(error, _)| error.downcast_ref::<Error>())
    }
    assert!(matches!(embedded(&loaded), Some(Error::Undetermined { .. })));
    assert!(matches!(
        embedded(&start_as_managed(not_installed())),
        Some(Error::Blob { .. })
    ));
    // A kept error states no shape of its own: the walks read the error it holds.
    let kept = Error::Kept(Arc::new(loaded));
    assert!(kept.pieces().is_none());
    assert_eq!(kept.report().to_string(), kept.unkept().report().to_string());
    assert!(kept.report().to_string().ends_with(". re-run as root"));
    assert!(not_installed().pieces().is_none());
    assert!(step("a", inner()).pieces().is_none());
}

/// A variant whose `#[error]` is `Written` renders its pieces, so `pieces` must classify it: none of them
/// is left unclassified, which would be a `Display` with nothing to write.
#[skuld::test]
fn every_variant_written_from_its_pieces_is_classified_and_renders_as_them() {
    let io = || std::io::Error::other("io");
    let boxed = |e: Error| Box::new(e);
    let written = [
        Error::RawOs { os: io() },
        Error::Both {
            first: boxed(not_installed()),
            then: boxed(not_installed()),
        },
        Error::ProcessWaitTimeout {
            id: "x".to_string(),
            pid: 1,
            waited: Duration::ZERO,
            terminate_failed: Some(Arc::new(io())),
            note: "n".to_string(),
            hints: Vec::new(),
        },
        Error::LoadedStateInDoubt {
            id: "x".to_string(),
            read_failed: boxed(not_installed()),
            restore_failed: None,
        },
        Error::StaleJobBootedOut {
            id: "x".to_string(),
            path: PathBuf::new(),
            found: Occupant::File,
        },
        start_as_managed(not_installed()),
        Error::ProcessExitUnconfirmed {
            id: "x".to_string(),
            terminate_failed: Arc::new(io()),
            source: boxed(not_installed()),
        },
        Error::ProcessNotHeld {
            id: "x".to_string(),
            hold_failed: io(),
            source: boxed(not_installed()),
        },
        Error::ManagerUnreadAfterOpenRefused {
            pid: 7,
            open_refused: io(),
            source: boxed(not_installed()),
        },
        Error::OutputAlsoFailed {
            id: "x".to_string(),
            shown: boxed(not_installed()),
            source: boxed(not_installed()),
        },
        Error::NotStarted {
            id: "x".to_string(),
            account: StartAccount::Manager(boxed(not_installed())),
        },
        diagnosed(RefusalCode::Os(2), not_installed()),
        Error::no_account(AccountKey::Uid(1)),
        Error::WithLogTail {
            log: LogTail::default(),
            failed: boxed(not_installed()),
        },
    ];
    for e in &written {
        let pieces = e.pieces().unwrap_or_else(|| panic!("{e:?} is written from its pieces"));
        assert_eq!(e.to_string(), pieces.to_string(), "{e:?}");
    }
}

/// A kept error answers `stderr` as the error it holds, however deep.
#[skuld::test]
fn a_kept_commands_stderr_is_the_commands() {
    let command = Error::Command {
        command: "systemctl start x".to_string(),
        status: exit_status(1),
        stderr: "Access denied".to_string(),
    };
    let kept = Error::Kept(Arc::new(Error::Kept(Arc::new(command))));
    assert_eq!(kept.stderr(), Some("Access denied"));
    assert_eq!(Error::Kept(Arc::new(not_installed())).stderr(), None);
}

#[skuld::test]
fn both_is_indeterminate_only_when_both_halves_are() {
    let both = |first: Error, then: Error| Error::Both {
        first: Box::new(first),
        then: Box::new(then),
    };
    assert!(both(in_doubt(), in_doubt()).is_indeterminate());
    assert!(!both(in_doubt(), not_installed()).is_indeterminate());
    assert!(!both(not_installed(), in_doubt()).is_indeterminate());
    assert!(!both(not_installed(), not_installed()).is_indeterminate());
}

#[skuld::test]
fn a_step_over_an_indeterminate_error_is_indeterminate() {
    let step = |source: Error| Error::Step {
        what: "x".to_string(),
        hints: Vec::new(),
        source: Box::new(source),
    };
    assert!(step(in_doubt()).is_indeterminate());
    assert!(!step(not_installed()).is_indeterminate());
}

// Wording of each variant's report ====================================================================================

pub(crate) fn id() -> String {
    "x".to_string()
}

#[skuld::test]
fn report_of_a_failed_command_ends_in_its_stderr_only_when_it_wrote_some() {
    let status = exit_status(1);
    let e = |stderr: &str| Error::Command {
        command: "systemctl start x".to_string(),
        status,
        stderr: stderr.to_string(),
    };
    assert_eq!(
        e("").report().to_string(),
        format!("`systemctl start x` failed ({status})")
    );
    assert_eq!(
        e("Access denied").report().to_string(),
        format!("`systemctl start x` failed ({status}): Access denied")
    );
}

#[skuld::test]
fn report_of_a_command_that_could_not_run_prints_its_cause_once() {
    let e = Error::Spawn {
        command: "systemctl start x".to_string(),
        source: std::io::Error::other("no such file").into(),
    };
    assert_eq!(
        e.report().to_string(),
        "failed to run `systemctl start x`: no such file"
    );
}

#[skuld::test]
fn report_of_a_task_contradiction_states_both_answers() {
    let report = |update| {
        Error::TaskContradiction {
            task: "t".to_string(),
            update,
        }
        .report()
        .to_string()
    };
    assert_eq!(
        report(true),
        "Task Scheduler shows the task `t`, but says it does not exist when asked to update it. Run the command again"
    );
    assert_eq!(
        report(false),
        "Task Scheduler says there is no task `t`, but says there is one when asked to create it. Run the command again"
    );
}

#[skuld::test]
fn report_of_a_concurrent_change_names_where_it_was_read() {
    assert_eq!(
        Error::ConcurrentChange { id: id(), path: None }.report().to_string(),
        "`x` changed after goetia read it, so goetia did nothing further. Run the command again"
    );
    assert_eq!(
        Error::ConcurrentChange {
            id: id(),
            path: Some(PathBuf::from("/p"))
        }
        .report()
        .to_string(),
        "`x` changed after goetia read it at /p, so goetia did nothing further. Run the command again"
    );
}

#[skuld::test]
fn report_of_a_stranded_quarantine() {
    let e = Error::QuarantineStranded {
        id: id(),
        quarantine: PathBuf::from("/q"),
        occupied: PathBuf::from("/u"),
    };
    assert_eq!(
        e.report().to_string(),
        "the original unit file of `x` is at /q and cannot go back: another file is at /u. Compare the two files, \
         leave the right one at /u and delete the other"
    );
}

#[skuld::test]
fn report_of_an_ambiguous_install() {
    let e = Error::AmbiguousInstall {
        id: id(),
        paths: [PathBuf::from("/a"), PathBuf::from("/b")],
    };
    assert_eq!(
        e.report().to_string(),
        "`x` has a plist in both /a and /b. Remove one of them, then run the command again"
    );
}

#[skuld::test]
fn report_of_a_launch_that_never_ran_its_program() {
    let cases = [
        (
            LaunchEnd::CannotExecute {
                path: PathBuf::from("/opt/x"),
            },
            "launchd cannot run /opt/x: it is missing, not executable, or not a program this Mac can run. Check that the file is there, is executable and is built for this Mac, then run `goetia daemon start x` again: launchd does not try again by itself",
        ),
        (
            LaunchEnd::NoAccount {
                name: "frp".to_string(),
            },
            "the account `frp` does not exist",
        ),
    ];
    for (end, said) in cases {
        let failed = Error::NotStarted {
            id: id(),
            account: StartAccount::Launch(end),
        };
        assert_eq!(failed.report().to_string(), format!("`x` did not start: {said}"));
        assert!(!failed.is_indeterminate());
    }
}

/// systemd may be trying again by now, or have left a process behind: goetia adds no claim to the manager's words.
#[skuld::test]
fn report_of_a_start_the_manager_accounts_for_is_its_account_alone() {
    let failed = Error::NotStarted {
        id: id(),
        account: StartAccount::Manager(Box::new(Error::Command {
            command: "systemctl start x".to_string(),
            status: exit_status(1),
            stderr: "Job for x.service failed.\n".to_string(),
        })),
    };
    let report = failed.report().to_string();
    assert!(
        report.starts_with("`x` did not start: `systemctl start x` failed ("),
        "{report}"
    );
    assert!(report.ends_with("): Job for x.service failed.\n"), "{report}");
}

/// The log is what the CLI prints under the error, and never part of its text; it is found under the words a verb
/// adds.
#[skuld::test]
fn a_log_tail_changes_nothing_of_the_failure_it_is_added_to() {
    let failed = || Error::NotStarted {
        id: id(),
        account: StartAccount::Manager(Box::new(Error::RawOs {
            os: std::io::Error::from_raw_os_error(2),
        })),
    };
    let with_log = Error::WithLogTail {
        log: LogTail(vec![crate::manager::Excerpt::NoLog(
            crate::manager::NoLog::NativeService { id: id() },
        )]),
        failed: Box::new(failed()),
    };
    assert_eq!(with_log.report().to_string(), failed().report().to_string());
    assert_eq!(with_log.raw_os_error(), Some(2));
    assert!(failed().log_tail().is_none());
    assert_eq!(with_log.log_tail().map(|log| log.0.len()), Some(1));

    let restarted = Error::Step {
        what: "restart".to_string(),
        hints: Vec::new(),
        source: Box::new(with_log),
    };
    assert_eq!(restarted.log_tail().map(|log| log.0.len()), Some(1));
}

#[skuld::test]
fn report_of_a_start_whose_state_is_not_established() {
    assert_eq!(
        Error::StartUnconfirmed {
            id: id(),
            doubt: StartDoubt::NoState
        }
        .report()
        .to_string(),
        "`x` may not have started: its state is not established"
    );
    assert_eq!(
        Error::StartUnconfirmed {
            id: id(),
            doubt: StartDoubt::Unloaded
        }
        .report()
        .to_string(),
        "`x` may not have started: it was unloaded from launchd during the start, by a `goetia daemon stop x` for example"
    );
    for (doubt, said) in [
        (
            StartDoubt::OtherEnd("OS_REASON_CODESIGNING".to_string()),
            "launchd says its launch ended with `OS_REASON_CODESIGNING`, which does not tell whether the program ran",
        ),
        (
            StartDoubt::HeldBack,
            "launchd holds it back, for a reason goetia does not know. Run `launchctl print system/x` to see what \
             launchd says of it",
        ),
    ] {
        let open = Error::StartUnconfirmed { id: id(), doubt };
        assert_eq!(open.report().to_string(), format!("`x` may not have started: {said}"));
        assert!(open.is_indeterminate());
    }
    let cannot_tell = Error::StartUnconfirmed {
        id: id(),
        doubt: StartDoubt::ExitCode78 { finding: None },
    };
    let unreadable = Error::StartUnconfirmed {
        id: id(),
        doubt: StartDoubt::Unreadable(Box::new(Error::RawOs {
            os: std::io::Error::from_raw_os_error(2),
        })),
    };
    let report = unreadable.report().to_string();
    assert!(
        report.starts_with("`x` may not have started: its state cannot be read: "),
        "{report}"
    );
    assert!(unreadable.is_indeterminate());
    assert_eq!(
        cannot_tell.report().to_string(),
        "`x` may not have started: its launch ended with exit code 78, which launchd also leaves when it cannot run \
         the program (a missing interpreter or `cwd`)"
    );
}

#[skuld::test]
fn report_of_a_stop_that_cannot_tell_no_process_is_left() {
    assert_eq!(
        Error::StopUnconfirmed {
            id: id(),
            shown: "launchd shows its job with no process and no state".to_string(),
            hints: vec!["Run `goetia daemon stop x` again".into()],
        }
        .report()
        .to_string(),
        "`x` may not have stopped: launchd shows its job with no process and no state. Run `goetia daemon stop x` \
         again"
    );
}

/// A kill says what is known of the process: signalled with its exit not established, signalled and
/// exited with the manager's record unconfirmed, or already exited before any signal with the record
/// unconfirmed. What failed is printed under it; the variant is indeterminate whatever that was.
#[skuld::test]
fn report_of_a_kill_says_what_is_known_of_the_process() {
    for (progress, text) in [
        (
            KillProgress::Signalled,
            "process 7 was signalled, but goetia could not establish that it exited: `x` is not installed",
        ),
        (
            KillProgress::Exited,
            "process 7 was signalled and has exited, but goetia could not confirm that the manager recorded it: `x` is not installed",
        ),
        (
            KillProgress::AlreadyGone,
            "process 7 had already exited, but goetia could not confirm that the manager recorded it: `x` is not installed",
        ),
    ] {
        let e = Error::KillUnconfirmed {
            pid: 7,
            progress,
            source: Box::new(not_installed()),
        };

        assert!(e.is_indeterminate());
        assert!(matches!(e.cause(), Error::KillUnconfirmed { .. }));
        assert_eq!(e.report().to_string(), text);
    }
}

#[skuld::test]
fn loaded_job_of_a_service_is_unchanged() {
    assert_eq!(
        Error::LoadedJob {
            id: id(),
            kind: DaemonKind::Service
        }
        .report()
        .to_string(),
        "`x` is loaded in launchd, which cannot update a loaded job. The installed plist is unchanged. Run `goetia \
         daemon stop x`, also if it is not running, then install again and start it"
    );
}

#[skuld::test]
fn loaded_job_words_the_task_case() {
    assert_eq!(
        Error::LoadedJob {
            id: id(),
            kind: DaemonKind::Task
        }
        .report()
        .to_string(),
        "`x` has a run in flight, and launchd cannot replace its plist under one. The installed plists are unchanged. \
         Run `goetia daemon stop x`, then install again"
    );
}

#[skuld::test]
fn report_of_a_missing_password() {
    for (kind, noun) in [(DaemonKind::Service, "service"), (DaemonKind::Task, "task")] {
        assert_eq!(
            Error::PasswordRequired {
                account: "DOM\\bob".to_string(),
                kind,
                absence: PromptAbsence::NoPrompt,
            }
            .report()
            .to_string(),
            format!(
                "{noun} account `DOM\\bob` needs a password. Set GOETIA_SERVICE_PASSWORD and run the command again"
            )
        );
    }
}

/// A command that did not ask says how to be asked, where it can be: without `--no-interactive` on a console, from a
/// console when stdin is none, without redirecting stderr when stdin is a console and stderr no terminal, both when
/// neither is, and in a console window or with `--interactive` when the console has no window. Told not to with no
/// console, only the variable can give the password.
#[skuld::test]
fn report_of_a_missing_password_names_how_to_be_asked_for_it() {
    for (absence, remedy) in [
        (
            PromptAbsence::Declined,
            "Set GOETIA_SERVICE_PASSWORD and run the command again, or run it without `--no-interactive` to be asked \
             for it",
        ),
        (
            PromptAbsence::NoConsole,
            "Set GOETIA_SERVICE_PASSWORD and run the command again, or run it from a console to be asked for it",
        ),
        (
            PromptAbsence::StderrRedirected,
            "Set GOETIA_SERVICE_PASSWORD and run the command again, or run it without redirecting stderr to be asked \
             for it",
        ),
        (
            PromptAbsence::NoConsoleAndStderrRedirected,
            "Set GOETIA_SERVICE_PASSWORD and run the command again, or run it from a console without redirecting \
             stderr to be asked for it",
        ),
        (
            PromptAbsence::NoConsoleWindow,
            "Set GOETIA_SERVICE_PASSWORD and run the command again, or run it in a console window, or with \
             `--interactive`, to be asked for it",
        ),
        (
            PromptAbsence::DeclinedWithoutConsole,
            "Set GOETIA_SERVICE_PASSWORD and run the command again",
        ),
    ] {
        assert_eq!(
            Error::PasswordRequired {
                account: "DOM\\bob".to_string(),
                kind: DaemonKind::Task,
                absence,
            }
            .report()
            .to_string(),
            format!("task account `DOM\\bob` needs a password. {remedy}")
        );
    }
}

/// A password the account rejects names what the person does for each place it may have come from. A service that
/// cannot log on may have causes other than its password, and keeps the password it was installed with, so it is
/// installed again to change it.
#[skuld::test]
fn report_of_a_rejected_password_names_what_works() {
    let source = |text: &str| -> BoxError { Box::new(std::io::Error::other(text.to_owned())) };
    let task = Error::TaskPasswordRejected {
        task: "nightly".to_owned(),
        source: source("wrong password"),
    };
    let service = Error::ServiceLogonFailed {
        service: "frpc".to_owned(),
        source: source("logon failure"),
    };
    let no_account = Error::ServiceLogonFailed {
        service: "frpc".to_owned(),
        source: Box::new(Error::Diagnosed {
            finding: Finding::AccountNotFound {
                account: AccountKey::Name("ghost".to_owned()),
            },
            code: RefusalCode::Os(1069),
            refusal: Box::new(Error::RawOs {
                os: std::io::Error::from_raw_os_error(1069),
            }),
        }),
    };
    for (rejected, said) in [
        (
            no_account,
            "failed to start the service `frpc`: user `ghost` was not found on this machine. (os error 1069). If the \
             account was deleted, create it, then uninstall the daemon and install it again. Or give the daemon another \
             `user:` and install it",
        ),
        (
            task,
            "failed to register the task `nightly`: wrong password. The account rejected the password. If the \
             password came from GOETIA_SERVICE_PASSWORD, set the variable to the account's password. Run the command \
             again to retry this task",
        ),
        (
            service,
            "failed to start the service `frpc`: logon failure. The account could not log on: the password may be \
             wrong, or the account may lack the right to log on as a service or be disabled, locked out or expired. \
             A service keeps the password it was installed with: if that is wrong, uninstall the daemon and install \
             it again with the right one, correcting GOETIA_SERVICE_PASSWORD first if the password came from it",
        ),
    ] {
        assert_eq!(rejected.report().to_string(), said, "{rejected:?}");
    }
}

/// A Ctrl+C at a password prompt stops the command, wherever the error that says so ends up: bare, under the step
/// that asked, kept, or beside the failure that led to the ask. A cancelled prompt stops nothing.
#[skuld::test]
fn an_interrupted_prompt_is_found_wherever_it_is_carried() {
    let interrupted = || Error::PromptInterrupted {
        account: "alice".to_owned(),
        kind: DaemonKind::Task,
    };
    let other = || Error::os("read", std::io::Error::other("failed"));
    for (error, expected) in [
        (interrupted(), true),
        (
            Error::Step {
                what: "enable".to_owned(),
                hints: Vec::new(),
                source: Box::new(interrupted()),
            },
            true,
        ),
        (Error::Kept(Arc::new(interrupted())), true),
        (
            Error::Both {
                first: Box::new(other()),
                then: Box::new(interrupted()),
            },
            true,
        ),
        (
            Error::Both {
                first: Box::new(interrupted()),
                then: Box::new(other()),
            },
            true,
        ),
        (
            Error::PromptCancelled {
                account: "alice".to_owned(),
                kind: DaemonKind::Task,
            },
            false,
        ),
        (other(), false),
    ] {
        assert_eq!(error.interrupted(), expected, "{error:?}");
    }
}

#[skuld::test]
fn report_of_a_request_that_enqueued_nothing() {
    let e = |diagnostic: Option<&str>| Error::NotEnqueued {
        request: "systemctl start x".to_string(),
        diagnostic: diagnostic.map(str::to_string),
    };
    assert_eq!(
        e(Some("no such unit")).report().to_string(),
        "`systemctl start x` exited 0 without enqueuing a job, so the manager did not act on it: no such unit"
    );
    assert_eq!(
        e(None).report().to_string(),
        "`systemctl start x` exited 0 without enqueuing a job, so the manager did not act on it and said nothing \
         about why"
    );
}

#[skuld::test]
fn report_of_an_incomplete_answer() {
    let e = Error::IncompleteAnswer {
        command: "systemctl show x".to_string(),
        missing: vec!["LoadState".to_string(), "ActiveState".to_string()],
    };
    assert_eq!(
        e.report().to_string(),
        "`systemctl show x` answered without LoadState, ActiveState, so goetia cannot tell its live state"
    );
}

#[skuld::test]
fn report_of_a_unit_the_manager_has_not_loaded() {
    assert_eq!(
        Error::UnitNotLoaded {
            unit: "x.service".to_string()
        }
        .report()
        .to_string(),
        "systemd has not loaded the unit file goetia finds installed for `x.service` (`LoadState=not-found`), so what \
         it reports is not that unit's state"
    );
}

#[skuld::test]
fn report_of_a_reservation_prints_its_cause_once() {
    let e = |id: Option<&str>| Error::Reservation {
        id: id.map(str::to_string),
        source: std::io::Error::other("boom"),
    };
    assert_eq!(
        e(Some("x")).report().to_string(),
        "no thread or temporary file could be made for a request, so none was sent: boom"
    );
    assert_eq!(
        e(None).report().to_string(),
        "no thread or temporary file could be made for a request, so none was sent: boom"
    );
}

#[skuld::test]
fn report_of_a_path_that_is_not_a_directory() {
    assert_eq!(
        Error::NotADirectory {
            path: PathBuf::from("/p")
        }
        .report()
        .to_string(),
        "the path /p is not a directory, so it cannot be a daemon's cwd or log directory"
    );
}

#[skuld::test]
fn report_of_a_refused_directory_names_the_path_and_why() {
    let e = Error::DirectoryRefused {
        path: PathBuf::from("/p"),
        why: "it is not under a root".to_string(),
        hints: vec!["Create it first".into()],
    };
    assert_eq!(
        e.report().to_string(),
        "refusing /p for a daemon's cwd or log directory: it is not under a root. Create it first"
    );
    assert!(std::error::Error::source(&e).is_none());
}

#[skuld::test]
fn report_of_an_unsafe_folder_names_the_path_the_account_and_the_right() {
    let e = Error::FolderUnsafe {
        path: PathBuf::from("/p"),
        account: "Users".to_string(),
        right: CHANGE_PERMISSIONS_OF,
        role: Box::new(FolderRole::Shim),
    };
    assert_eq!(
        e.report().to_string(),
        "refusing to use /p: Users can change permissions of it, so it could replace what goetia keeps in it. \
         Fix the permissions of /p"
    );
    assert!(std::error::Error::source(&e).is_none());
}

/// What a refusal of a daemon's own log prints: the route to a path that passes, or, for a volume, what to do
/// instead. No command, whatever was refused.
#[skuld::test]
fn report_of_an_unsafe_daemon_log_gives_the_route_to_a_path_that_passes() {
    let unsafe_log = |path: &str, right: &'static str, refused: LogRefusal| {
        Error::FolderUnsafe {
            path: PathBuf::from(path),
            account: "Users".to_string(),
            right,
            role: Box::new(FolderRole::DaemonLog {
                daemon: "Daemon".to_string(),
                refused,
            }),
        }
        .report()
        .to_string()
    };
    let lead = "so it could point the log of the daemon, which runs as Daemon, at any file Daemon can write.";
    let tail = "Or remove `logs:` to use goetia's own log";

    assert_eq!(
        unsafe_log(r"C:\logs\app", "add entries to", LogRefusal::Permissions),
        format!(
            "refusing to use C:\\logs\\app: Users can add entries to it, {lead} Name a `logs:` path in a folder of its own \
             that does not exist yet (install prints the commands that make it), in folders that account cannot \
             change. {tail}"
        )
    );
    assert_eq!(
        unsafe_log(r"E:\", "bypass access control on", LogRefusal::Volume),
        format!(
            "refusing to use E:\\: Users can bypass access control on it, {lead} Put `logs:` on an NTFS volume, which keeps permissions. {tail}"
        )
    );
}

fn folder_not_as_made(remedy: OwnFolderRemedy) -> Error {
    Error::FolderNotAsMade {
        path: PathBuf::from("/p"),
        found: Box::new(OwnFolderFound::Folder {
            differences: vec!["owner: a; goetia sets b".to_string(), "missing: c".to_string()],
            remedy,
        }),
    }
}

#[skuld::test]
fn report_of_a_folder_that_is_not_as_made_lists_what_differs_and_ends_with_the_command() {
    let e = folder_not_as_made(OwnFolderRemedy::TakeOver {
        command: "mend /p".to_string(),
    });
    assert_eq!(
        e.report().to_string(),
        "refusing /p: its owner or permissions are not those goetia gives the folder. What differs:\n    - owner: a; \
         goetia sets b\n    - missing: c\nAn older goetia may have made the folder this way, or somebody changed it. \
         First make sure the folder has not been tampered with: that it is still a folder and not a link, and that \
         nothing is in it that you do not expect. Then run this command in an elevated Command Prompt or PowerShell. \
         Until it is done, other accounts may still be able to change the folder, so look again after it, and only \
         then run the goetia command again. The command gives the folder goetia's owner and permissions, and keeps the \
         logs and records in it:\n    mend /p"
    );
    assert!(std::error::Error::source(&e).is_none());
}

#[skuld::test]
fn report_of_a_folder_to_be_moved_aside_says_why_and_ends_with_the_command() {
    let e = folder_not_as_made(OwnFolderRemedy::MoveAside {
        command: "move /p".to_string(),
    });
    assert_eq!(
        e.report().to_string(),
        "refusing /p: its owner or permissions are not those goetia gives the folder. What differs:\n    - owner: a; \
         goetia sets b\n    - missing: c\nAn older goetia may have made the folder this way, or somebody changed it. \
         Another account may have put something in the folder, or in the `logs` or `runs` in it, or have it open, and \
         new permissions would not take that back. So move the folder aside, and goetia makes a new one. \
         The logs and run records are kept in the moved folder. Other accounts \
         may still be able to read or change them, so make sure they have not been tampered with before you rely on \
         them, and delete the folder when you no longer need it. First stop every daemon that goetia installed, as \
         Windows does not rename a folder while something in it is open. Then run the command below in an elevated \
         Command Prompt or PowerShell, and then `goetia daemon install` for every daemon:\n    move /p"
    );
}

/// It does not say that the permissions are wrong: an account that is no administrator may not read those of a folder
/// that is as goetia makes it. Nor that an older goetia may have left it so: none did.
#[skuld::test]
fn report_of_a_folder_whose_permissions_may_not_be_read_says_so_and_ends_with_the_command() {
    let e = Error::FolderNotAsMade {
        path: PathBuf::from("/p"),
        found: Box::new(OwnFolderFound::Unreadable {
            command: "move /p".to_string(),
        }),
    };
    assert_eq!(
        e.report().to_string(),
        "refusing /p: goetia may not read its owner and permissions (access denied). If you did not run goetia as an \
         administrator, do that first: a folder goetia made lets every administrator read them. Otherwise move the \
         folder aside, and goetia makes a new one. The logs and run records are kept in the moved folder. Other accounts \
         may still be able to read or change them, so make sure they have not been tampered with before you rely on \
         them, and delete the folder when you no longer need it. First stop every daemon that goetia installed, as \
         Windows does not rename a folder while something in it is open. Then run the command below in an elevated \
         Command Prompt or PowerShell, and then `goetia daemon install` for every daemon:\n    move /p"
    );
}

/// The command's own install makes what goetia keeps for that daemon alone.
#[skuld::test]
fn report_of_a_link_in_the_place_of_goetias_folder_names_the_path_and_the_way_out() {
    let e = Error::FolderNotAsMade {
        path: PathBuf::from("/p"),
        found: Box::new(OwnFolderFound::NotAFolder),
    };
    assert_eq!(
        e.report().to_string(),
        "refusing /p: it is a link or not a folder. Delete the link or file itself, not what a link leads to, and run \
         the command again: goetia makes the folder. Then install every daemon again: only its own install makes what \
         goetia keeps for it there"
    );
}

#[skuld::test]
fn report_of_a_folder_not_as_judged_names_both_paths_and_the_way_out() {
    let e = Error::FolderNotAsJudged {
        path: PathBuf::from(r"C:\p\parent"),
        judged: PathBuf::from(r"C:\q\checked"),
    };
    assert_eq!(
        e.report().to_string(),
        "refusing to make a folder in C:\\p\\parent: it, or a link on the way to it, changed since goetia checked it \
         (C:\\q\\checked). Install again to check it as it is now"
    );
}

#[skuld::test]
fn report_of_a_link_at_a_folder_goetia_just_made_names_it_and_the_way_out() {
    let e = Error::OwnFolderLink {
        path: PathBuf::from(r"C:\p\shims"),
        kind: OwnFolderKind::JustMade,
    };
    assert_eq!(
        e.report().to_string(),
        "refusing to make a folder in C:\\p\\shims: it is a link, which goetia did not make. Delete the link and \
         run the command again"
    );
}

/// The command's own install makes the folder again, and what goetia keeps in it for that daemon alone.
#[skuld::test]
fn report_of_a_link_at_goetia_says_to_run_the_command_again_and_reinstall_every_daemon() {
    let e = Error::OwnFolderLink {
        path: PathBuf::from(r"C:\p\Goetia"),
        kind: OwnFolderKind::Goetia,
    };
    assert_eq!(
        e.report().to_string(),
        "refusing to make a folder in C:\\p\\Goetia: it is a link, which goetia did not make. Delete the link, run the \
         command again and install every daemon again"
    );
}

/// `runs` holds every task's records directory, so running one task's install again leaves the others without one.
#[skuld::test]
fn report_of_a_link_at_runs_says_to_reinstall_every_task() {
    let e = Error::OwnFolderLink {
        path: PathBuf::from(r"C:\p\runs"),
        kind: OwnFolderKind::Runs,
    };
    assert_eq!(
        e.report().to_string(),
        "refusing to make a folder in C:\\p\\runs: it is a link, which goetia did not make. Delete the link and \
         install every task again"
    );
}

#[skuld::test]
fn report_of_a_link_at_a_tasks_records_directory_names_it_and_the_way_out() {
    let e = Error::RecordsDirLink {
        path: PathBuf::from(r"C:\p\runs\task"),
    };
    assert_eq!(
        e.report().to_string(),
        r"the records folder C:\p\runs\task is a link, which goetia did not make. Uninstall the task, which removes the link"
    );
}

#[skuld::test]
fn report_of_a_missing_host_names_where_the_provider_placed_nothing() {
    let e = Error::ShimHostMissing {
        path: PathBuf::from(r"C:\p\host.exe"),
    };
    assert_eq!(
        e.report().to_string(),
        r"the shim provider placed no file at C:\p\host.exe, the service host it named"
    );
}

#[skuld::test]
fn report_of_a_folder_kept_after_a_delete_names_the_task_the_folder_and_the_cause() {
    let e = Error::TaskFolderKept {
        task: r"\Goetia\x".to_string(),
        folder: r"\Goetia".to_string(),
        source: Box::new(std::io::Error::other("refused")),
    };
    assert_eq!(
        e.report().to_string(),
        r"the task `\Goetia\x` is deleted, but its empty folder `\Goetia` could not be removed: refused"
    );
}

#[skuld::test]
fn report_of_a_host_without_a_marker_names_the_path() {
    let e = Error::ShimMarkerMissing {
        path: PathBuf::from("/h.exe"),
    };
    assert_eq!(
        e.report().to_string(),
        "the program /h.exe is not a goetia service host: it carries no version marker. Build it with \
         `goetia::shim::main()`"
    );
    assert!(std::error::Error::source(&e).is_none());
}

#[skuld::test]
fn report_of_a_host_of_another_version_names_both_versions() {
    let e = Error::ShimMarkerVersion {
        path: PathBuf::from("/h.exe"),
        found: "0.1.0".to_string(),
        expected: "0.2.0".to_string(),
    };
    assert_eq!(
        e.report().to_string(),
        "the service host /h.exe is of version 0.1.0, and this goetia is version 0.2.0. Build the host again with this \
         version"
    );
    assert!(std::error::Error::source(&e).is_none());
}

#[skuld::test]
fn report_of_a_build_without_a_stock_shim_names_the_variable_and_the_feature() {
    assert_eq!(
        Error::ShimNotEmbedded.report().to_string(),
        "built without a stock shim: GOETIA_SHIM_EXE was not set under the goetia-shim feature"
    );
}

#[skuld::test]
fn report_of_a_missing_sibling_shim_names_its_path() {
    let e = Error::SiblingShimMissing {
        path: PathBuf::from("/b/goetia-shim.exe"),
    };
    assert_eq!(
        e.report().to_string(),
        "the stock shim /b/goetia-shim.exe is missing. Put goetia-shim.exe beside goetia.exe"
    );
    assert!(std::error::Error::source(&e).is_none());
}

/// The error holds the file's exact bytes: the human report escapes them, as it does every quoted
/// value, and the `--json` report writes them as they are. A backslash is not doubled.
#[skuld::test]
fn report_of_a_host_version_holds_the_file_supplied_bytes_exactly_and_the_sink_escapes() {
    let e = Error::ShimMarkerVersion {
        path: PathBuf::from("/h.exe"),
        found: "\u{1b}[31m\n\\".to_string(),
        expected: "0.2.0".to_string(),
    };
    assert_eq!(
        e.report().to_string(),
        "the service host /h.exe is of version \\u{1b}[31m\\u{a}\\, and this goetia is version 0.2.0. Build the host \
         again with this version"
    );
    assert_eq!(
        e.report_unescaped().to_string(),
        "the service host /h.exe is of version \u{1b}[31m\n\\, and this goetia is version 0.2.0. Build the host again \
         with this version"
    );
}

/// The mismatch names both hosts and both causes, and has no source and no OS code to report.
#[skuld::test]
fn report_of_a_host_mismatch_names_both_hosts_and_both_causes() {
    let host = |exe: &str| crate::shim::HostCommand {
        exe: PathBuf::from(exe),
        args: vec!["--service-host".to_string()],
    };
    let e = Error::ShimHostMismatch {
        rendered: Box::new(host("/a/old.exe")),
        provided: Box::new(host("/a/new.exe")),
    };
    assert_eq!(
        e.report().to_string(),
        "the service host this install rendered is /a/old.exe [\"--service-host\"], but the provider placed \
         /a/new.exe [\"--service-host\"]. Nothing was registered. Run the install again: the host may have changed \
         while this one waited for the lock. If it happens again, the provider's `preview` and `provide` disagree"
    );
    assert!(!e.is_indeterminate());
    assert!(std::error::Error::source(&e).is_none());
    assert_eq!(e.raw_os_error(), None);
}

#[skuld::test]
fn report_of_an_invalid_password_variable_has_no_source() {
    let e = Error::InvalidPassword {
        variable: "GOETIA_SERVICE_PASSWORD".to_string(),
    };
    assert_eq!(
        e.report().to_string(),
        "`GOETIA_SERVICE_PASSWORD` is set but its value is not valid Unicode"
    );
    assert!(std::error::Error::source(&e).is_none());
}

#[skuld::test]
fn report_of_a_blocked_put_back_says_gone_or_replaced() {
    let e = |found| Error::PutBackBlocked {
        path: PathBuf::from("/p"),
        found,
    };
    assert_eq!(
        e(PutBackFound::Gone).report().to_string(),
        "the plist /p no longer exists"
    );
    assert_eq!(
        e(PutBackFound::Replaced).report().to_string(),
        "the plist /p no longer holds what install wrote"
    );
}

#[skuld::test]
fn report_of_a_loaded_state_in_doubt_prints_each_cause_once() {
    const OPEN: &str = "`x`'s plist was written, but whether launchd has its job loaded could not be read (failed to \
         read /r: read boom), so goetia cannot tell whether a loaded job holds the old definition or the new one. ";
    let backed_out = Error::LoadedStateInDoubt {
        id: id(),
        read_failed: Box::new(os("read", "/r", "read boom")),
        restore_failed: None,
    };
    assert_eq!(
        backed_out.report().to_string(),
        format!(
            "{OPEN}The plist is back as it was before this install, so the change is not installed. If `x` is \
             installed, run `goetia daemon stop x` first. Then install again and start it"
        )
    );

    let stuck = Error::LoadedStateInDoubt {
        id: id(),
        read_failed: Box::new(os("read", "/r", "read boom")),
        restore_failed: Some(Box::new(os("write", "/p", "disk full"))),
    };
    let text = stuck.report().to_string();
    assert_eq!(
        text,
        format!(
            "{OPEN}The plist could not be put back as it was before this install: failed to write /p: disk full. Check \
             what is on disk first. If `x` is installed, run `goetia daemon stop x`. Then install again and start it"
        )
    );
    assert_eq!(text.matches("disk full").count(), 1, "{text}");
    assert_eq!(text.matches("read boom").count(), 1, "{text}");
}

#[skuld::test]
fn report_of_an_undetermined_id_names_the_failed_read_and_then_the_remedy() {
    let e = Error::Undetermined {
        id: id(),
        reason: Box::new(os("read", "/p", "denied")),
        recovery: "re-run as root".into(),
    };
    assert_eq!(
        e.report().to_string(),
        "cannot tell whether `x` is installed: failed to read /p: denied. re-run as root"
    );
    assert_eq!(hints(&e), ["re-run as root"]);
    assert!(!e.to_string().contains("re-run as root"), "Display drops the hint: {e}");
    assert!(matches!(
        std::error::Error::source(&e)
            .and_then(|s| s.downcast_ref::<Box<Error>>())
            .map(|b| &**b),
        Some(Error::Os { .. })
    ));
}

pub(crate) fn undetermined(recovery: &str) -> Error {
    Error::Undetermined {
        id: id(),
        reason: Box::new(os("read", "/p", "denied")),
        recovery: recovery.to_string().into(),
    }
}

#[skuld::test]
fn a_step_over_an_undetermined_id_prints_the_remedy_after_the_whole_chain() {
    let e = Error::Step {
        what: "check `x`".to_string(),
        hints: Vec::new(),
        source: Box::new(undetermined("re-run as root")),
    };
    assert_eq!(
        e.report().to_string(),
        "check `x`: cannot tell whether `x` is installed: failed to read /p: denied. re-run as root"
    );
    assert!(e.hints().is_empty(), "a step has no hint of its own");
}

#[skuld::test]
fn a_remedy_is_printed_once_however_many_halves_carry_it() {
    let e = Error::Both {
        first: Box::new(undetermined("re-run as root")),
        then: Box::new(undetermined("re-run as root")),
    };
    let text = e.report().to_string();
    assert_eq!(text.matches("re-run as root").count(), 1, "{text}");
    assert!(text.ends_with(". re-run as root"), "{text}");
}

#[skuld::test]
fn report_of_a_failure_without_a_remedy_ends_in_its_cause() {
    assert!(os("read", "/p", "denied").hints().is_empty());
    assert!(not_installed().hints().is_empty());
}

#[skuld::test]
fn report_of_a_request_in_doubt_keeps_its_note_before_its_cause() {
    let e = |note: Option<&str>, reached| Error::RequestInDoubt {
        request: "systemctl start x".to_string(),
        reached,
        note: note.map(str::to_string),
        hints: Vec::new(),
        source: std::io::Error::other("lost").into(),
    };
    assert_eq!(
        e(None, true).report().to_string(),
        "`systemctl start x` reached the service manager, but goetia lost track of it before its outcome was \
         confirmed: lost"
    );
    assert_eq!(
        e(Some("wrote the unit"), false).report().to_string(),
        "`systemctl start x` may have started before it failed, so it may or may not have reached the service \
         manager: wrote the unit: lost"
    );
    assert!(std::error::Error::source(&e(None, true)).is_some());
}

#[skuld::test]
fn a_request_in_doubt_takes_a_context_ahead_of_its_note() {
    let e = Error::RequestInDoubt {
        request: "r".to_string(),
        reached: false,
        note: None,
        hints: vec!["one".into()],
        source: std::io::Error::other("lost").into(),
    };
    let once = e.in_doubt_context("first".to_string(), Vec::new());
    let twice = once.in_doubt_context("second".to_string(), vec!["two".into()]);
    assert!(twice.is_indeterminate());
    assert!(
        twice
            .report()
            .to_string()
            .ends_with("manager: second: first: lost. one. two"),
        "{}",
        twice.report()
    );
    assert!(matches!(
        not_installed().in_doubt_context("x".to_string(), Vec::new()),
        Error::NotInstalled { .. }
    ));
}

#[skuld::test]
fn report_of_an_unestablished_restart_ends_in_the_refusal() {
    let e = Error::Unestablished {
        id: id(),
        refused: Box::new(os("start", "/p", "refused")),
    };
    assert_eq!(
        e.report().to_string(),
        "`x` was not restarted, and whether it still runs is not known: the stop was issued without waiting for it, \
         and the start that followed was refused: failed to start /p: refused. Run `goetia daemon status x` to see its \
         state"
    );
    assert!(e.is_indeterminate());
}

#[skuld::test]
fn an_account_lookup_that_failed_gives_its_cause_as_the_source() {
    let e = Error::AccountLookup {
        what: AccountFault::LookupFailed {
            account: AccountKey::Name("bob".to_string()),
            source: std::io::Error::other("EPERM").into(),
        },
    };
    assert_eq!(e.to_string(), "could not look up user `bob`");
    assert_eq!(e.report().to_string(), "could not look up user `bob`: EPERM");
    let source = std::error::Error::source(&e).expect("the lookup's own error");
    assert_eq!(source.to_string(), "EPERM");

    // The code of this one is in the message.
    let e = Error::AccountLookup {
        what: AccountFault::NotFound {
            account: AccountKey::Name("bob".to_string()),
            refusal: Some(std::io::Error::from_raw_os_error(1332)),
        },
    };
    assert!(std::error::Error::source(&e).is_none());
    assert_eq!(e.raw_os_error(), Some(1332));
}

/// `refusal`, for which goetia found that the program does not exist.
fn diagnosed(code: RefusalCode, refusal: Error) -> Error {
    Error::Diagnosed {
        finding: Finding::ProgramMissing {
            path: PathBuf::from("/opt/x"),
        },
        code,
        refusal: Box::new(refusal),
    }
}

/// A finding takes the place of the refusal's text, its hints and its stderr, and of nothing else.
#[skuld::test]
fn a_finding_keeps_the_refusals_code_and_exit_code() {
    let command = || Error::Command {
        command: "systemctl start x".to_string(),
        status: exit_status(1),
        stderr: "Job for x.service failed.\n".to_string(),
    };
    for (code, refusal, os_error, said) in [
        (
            RefusalCode::Os(2),
            Error::RawOs {
                os: std::io::Error::from_raw_os_error(2),
            },
            Some(2),
            "/opt/x does not exist. (os error 2)",
        ),
        (
            RefusalCode::Exit(Exit::Code(203)),
            command(),
            None,
            "/opt/x does not exist. (exit code 203)",
        ),
        // The shim's code is said, and not one of the OS that the refusal has too.
        (
            RefusalCode::Exit(Exit::Code(267)),
            Error::RawOs {
                os: std::io::Error::from_raw_os_error(5),
            },
            Some(5),
            "/opt/x does not exist. (exit code 267)",
        ),
        (
            RefusalCode::Exit(Exit::Code(203)),
            undetermined("re-run as root"),
            None,
            "/opt/x does not exist. (exit code 203)",
        ),
    ] {
        let e = diagnosed(code, refusal);
        assert_eq!(e.report().to_string(), said);
        assert_eq!(e.to_string(), said);
        assert_eq!(e.raw_os_error(), os_error, "{e:?}");
        assert!(matches!(e.cause(), Error::Diagnosed { .. }), "{e:?}");

        let failed = Error::NotStarted {
            id: id(),
            account: StartAccount::Manager(Box::new(e)),
        };
        assert_eq!(failed.report().to_string(), format!("`x` did not start: {said}"));
        assert_eq!(failed.raw_os_error(), os_error, "{failed:?}");
        assert!(!failed.is_indeterminate());
    }
}

#[skuld::test]
fn report_of_a_start_judged_as_managed_names_the_unreadable_blob_and_then_the_failure() {
    let e = Error::StartJudgedWithoutBlob {
        id: "x".to_string(),
        judged_as: crate::spec::Protocol::Native,
        blob: Arc::new(Error::blob("invalid blob JSON: EOF".to_string())),
        source: Box::new(os("start", "/p", "stopped")),
    };
    assert_eq!(
        e.report().to_string(),
        "its spec blob could not be read, so the start was judged as a `protocol: native` service's (goetia's metadata cannot \
         be used: invalid blob JSON: EOF): failed to start /p: stopped"
    );
    assert!(!e.is_indeterminate());
}

#[skuld::test]
fn an_undetermined_step_chain_gives_up_its_read_and_recovery() {
    let step = Error::Step {
        what: "check".to_string(),
        hints: Vec::new(),
        source: Box::new(undetermined("re-run as root")),
    };
    let (reason, recovery) = step.into_undetermined().expect("the chain ends in Undetermined");
    assert_eq!(reason.report().to_string(), "check: failed to read /p: denied");
    assert_eq!(recovery, "re-run as root".into());

    let other = Error::Step {
        what: "check".to_string(),
        hints: Vec::new(),
        source: Box::new(not_installed()),
    };
    let back = other.into_undetermined().expect_err("not an Undetermined");
    assert_eq!(back.report().to_string(), "check: `x` is not installed");
}

#[skuld::test]
fn a_failed_read_of_the_installed_host_is_found_under_every_wrapper_and_only_there() {
    let unreadable = || Error::InstalledUnreadable {
        id: "x".to_string(),
        source: Box::new(os("read", "/p", "denied")),
    };
    let step = |source: Error| Error::Step {
        what: "regenerate".to_string(),
        hints: Vec::new(),
        source: Box::new(source),
    };
    let start = |source: Error| Error::StartJudgedWithoutBlob {
        id: "x".to_string(),
        judged_as: crate::spec::Protocol::Native,
        blob: Arc::new(Error::blob(String::new())),
        source: Box::new(source),
    };

    assert!(unreadable().wraps_unreadable_host());
    assert!(step(unreadable()).wraps_unreadable_host());
    assert!(start(step(unreadable())).wraps_unreadable_host());
    assert!(Error::Kept(Arc::new(step(unreadable()))).wraps_unreadable_host());
    assert!(step(Error::Kept(Arc::new(unreadable()))).wraps_unreadable_host());

    assert!(!os("read", "/p", "denied").wraps_unreadable_host());
    assert!(!step(start(not_installed())).wraps_unreadable_host());
    assert!(!Error::Kept(Arc::new(step(os("read", "/p", "denied")))).wraps_unreadable_host());
}

// The OS error an error carries ---------------------------------------------------------------------------------------

fn os_code(code: i32) -> Error {
    Error::Os {
        what: "read".to_string(),
        path: None,
        source: std::io::Error::from_raw_os_error(code).into(),
    }
}

#[skuld::test]
fn the_os_error_is_found_through_every_wrapper() {
    let step = |source: Error| Error::Step {
        what: "step".to_string(),
        hints: Vec::new(),
        source: Box::new(source),
    };
    let undetermined = Error::Undetermined {
        id: "x".to_string(),
        reason: Box::new(step(os_code(5))),
        recovery: String::new().into(),
    };
    assert_eq!(os_code(5).raw_os_error(), Some(5));
    assert_eq!(step(undetermined).raw_os_error(), Some(5));
    assert_eq!(Error::Kept(Arc::new(step(os_code(6)))).raw_os_error(), Some(6));
    assert_eq!(step(not_installed()).raw_os_error(), None);
    assert_eq!(os("read", "/p", "no code").raw_os_error(), None);
}

/// Neither half of a `Both` is its `source`; the first with an OS error wins.
#[skuld::test]
fn the_os_error_of_a_both_is_the_first_halfs_else_the_seconds() {
    let both = |first: Error, then: Error| Error::Both {
        first: Box::new(first),
        then: Box::new(then),
    };
    let nested = Error::Step {
        what: "outer".to_string(),
        hints: Vec::new(),
        source: Box::new(both(not_installed(), os_code(7))),
    };

    assert_eq!(both(os_code(5), os_code(7)).raw_os_error(), Some(5));
    assert_eq!(both(not_installed(), os_code(7)).raw_os_error(), Some(7));
    assert_eq!(nested.raw_os_error(), Some(7));
    assert_eq!(both(not_installed(), not_installed()).raw_os_error(), None);
}

/// An error a variant writes into its own text is not its `source`.
#[skuld::test]
fn the_os_error_of_an_embedded_error_is_found() {
    let embedded = Error::LoadedStateInDoubt {
        id: "x".to_string(),
        read_failed: Box::new(os_code(8)),
        restore_failed: None,
    };
    let blob_unreadable = Error::StartJudgedWithoutBlob {
        id: "x".to_string(),
        judged_as: crate::spec::Protocol::Native,
        blob: Arc::new(os_code(9)),
        source: Box::new(not_installed()),
    };

    assert_eq!(embedded.raw_os_error(), Some(8));
    assert_eq!(blob_unreadable.raw_os_error(), Some(9));
}

/// A target passes goetia's own error through an `io::Error`, and an OS failure wraps that: the code
/// the embedded error carries is still found.
#[skuld::test]
fn the_os_error_inside_an_error_carried_by_an_io_error_is_found() {
    let carried = || {
        std::io::Error::other(Error::LoadedStateInDoubt {
            id: "x".to_string(),
            read_failed: Box::new(os_code(8)),
            restore_failed: None,
        })
    };

    assert_eq!(Error::os("read", carried()).raw_os_error(), Some(8));
    assert_eq!(
        Error::os("read", crate::error::within("the read", carried())).raw_os_error(),
        Some(8)
    );
    assert_eq!(
        Error::os("read", std::io::Error::other(not_installed())).raw_os_error(),
        None
    );
}

/// An `io::Error` that carries any error is searched through what it carries: a custom payload's
/// `source()` is its own, which skips the payload.
#[skuld::test]
fn the_os_error_inside_any_payload_of_an_io_error_is_found() {
    #[derive(Debug, thiserror::Error)]
    #[error("a payload")]
    struct Payload(#[source] std::io::Error);

    assert_eq!(
        Error::os("read", std::io::Error::other(std::io::Error::from_raw_os_error(8))).raw_os_error(),
        Some(8)
    );
    assert_eq!(
        Error::os(
            "read",
            std::io::Error::other(Payload(std::io::Error::from_raw_os_error(8)))
        )
        .raw_os_error(),
        Some(8)
    );
    assert_eq!(
        Error::os("read", std::io::Error::other(Payload(std::io::Error::other("x")))).raw_os_error(),
        None
    );
}

/// A source held as an `Arc<dyn Error>` (what `Blob` and `Invalid` keep) is no obstacle to the search: the
/// code under it is found, whether the shared error is the `io::Error` or carries one.
#[skuld::test]
fn the_os_error_under_a_shared_source_is_found() {
    #[derive(Debug, thiserror::Error)]
    #[error("a payload")]
    struct Payload(#[source] std::io::Error);

    let shared = |e: Payload| -> SharedError { Arc::new(e) };
    let code = || std::io::Error::from_raw_os_error(8);
    let blob = |source: SharedError| Error::Blob {
        message: "m".to_string(),
        source: Some(source),
    };
    let invalid = |source: SharedError| Error::Invalid {
        daemon: "d".to_string(),
        message: "m".to_string(),
        hints: Vec::new(),
        source: Some(source),
    };

    assert_eq!(blob(Arc::new(code())).raw_os_error(), Some(8));
    assert_eq!(invalid(Arc::new(code())).raw_os_error(), Some(8));
    assert_eq!(blob(shared(Payload(code()))).raw_os_error(), Some(8));
    assert_eq!(invalid(shared(Payload(code()))).raw_os_error(), Some(8));
    assert_eq!(Error::blob_from("m", code()).raw_os_error(), Some(8));
    assert_eq!(Error::os("read", shared(Payload(code()))).raw_os_error(), Some(8));
}

/// The search looks at an error, then at its `source()` chain, then at the errors its own text
/// embeds as causes.
#[skuld::test]
fn the_os_error_of_a_source_is_found_before_that_of_an_embedded_error() {
    let e = Error::StartJudgedWithoutBlob {
        id: "x".to_string(),
        judged_as: crate::spec::Protocol::Native,
        blob: Arc::new(os_code(9)),
        source: Box::new(os_code(10)),
    };
    assert_eq!(e.raw_os_error(), Some(10));
}

/// A failed attempt to end a process, which a timeout's text only mentions, is not what the timeout is.
#[skuld::test]
fn the_os_error_of_an_error_a_sentence_only_mentions_is_not_found() {
    let timeout = |terminate_failed| Error::ProcessWaitTimeout {
        id: "x".to_string(),
        pid: 1,
        waited: Duration::ZERO,
        terminate_failed,
        note: "wait".to_string(),
        hints: Vec::new(),
    };
    let failed = Arc::new(std::io::Error::from_raw_os_error(5));
    assert!(
        timeout(Some(Arc::clone(&failed)))
            .to_string()
            .contains("terminating it failed")
    );
    assert_eq!(timeout(Some(failed)).raw_os_error(), None);
}

/// The denied open of a failed privilege step is the failure's cause, and the step only told after it.
#[cfg(windows)]
#[skuld::test]
fn the_os_error_of_a_denied_open_is_the_opens_and_never_the_steps() {
    let pair = |primary: std::io::Error, second: std::io::Error| {
        Error::os("kill", crate::error::debug_privilege_also_failed(primary, second))
    };
    let coded = |code| std::io::Error::from_raw_os_error(code);
    assert_eq!(pair(coded(5), coded(8)).raw_os_error(), Some(5));
    assert_eq!(pair(std::io::Error::other("no code"), coded(8)).raw_os_error(), None);
}

/// An `Arc<io::Error>` (how `cosca` shares one) is looked through as the `io::Error` it holds.
#[skuld::test]
fn the_os_error_inside_a_shared_io_error_is_found() {
    let shared = || Arc::new(std::io::Error::from_raw_os_error(8));
    assert_eq!(Error::os("read", shared()).raw_os_error(), Some(8));
    assert_eq!(
        Error::os("read", std::io::Error::other(shared())).raw_os_error(),
        Some(8)
    );
}

#[skuld::test]
fn error_messages_and_exit_class() {
    let id = || "nightly".to_string();
    let pin = || PathBuf::from(r"C:\ProgramData\Goetia\runs\nightly\pin-1.pin");
    let cases = [
        (
            Error::NotATask { id: id() },
            "`nightly` is a service, and `run` applies only to a task",
            false,
        ),
        (
            Error::AlreadyRunning { id: id() },
            "`nightly` is already running, and `run` needs an idle task",
            false,
        ),
        (
            Error::StillRunning { id: id(), pid: 4242 },
            "`nightly` still has the run that was asked to stop (process 4242), so no start was issued",
            false,
        ),
        (
            Error::RetypeRunning {
                id: id(),
                old: crate::spec::DaemonKind::Service,
            },
            "`nightly` is running as a service, and changing it to a task removes it first",
            false,
        ),
        (
            Error::RetypeRunning {
                id: id(),
                old: crate::spec::DaemonKind::Task,
            },
            "`nightly` is running as a task, and changing it to a service removes it first",
            false,
        ),
        (
            Error::MarkedForDeletion {
                id: id(),
                kept_by: crate::error::RecordHolder::Service,
            },
            "`nightly` is being deleted and goes once it stops",
            false,
        ),
        (
            Error::MarkedForDeletion {
                id: id(),
                kept_by: crate::error::RecordHolder::Handle,
            },
            "the deleted Windows service `nightly` was still held open by a program after 10s; nothing was installed \
             or removed",
            false,
        ),
        (
            Error::AccountChangeRunning { id: id() },
            "`nightly` is running, and installing it as another account removes the running task first",
            false,
        ),
        (
            Error::StandinBlocked {
                id: id(),
                path: PathBuf::from("/run/systemd/system/nightly.service"),
            },
            "`nightly` cannot be uninstalled with `--no-stop`: `/run/systemd/system/nightly.service` is not goetia's, \
             and a run that is left needs that path",
            false,
        ),
        (
            Error::KeptAlive {
                id: id(),
                run: RunReading::InFlight,
            },
            "`nightly` cannot be uninstalled with `--no-stop`: launchd keeps its job alive, and it has a run in \
             flight. Nothing was changed",
            false,
        ),
        (
            Error::KeptAlive {
                id: id(),
                run: RunReading::NotRuledOut("launchd shows its job in state `waiting` with no process".to_string()),
            },
            "`nightly` cannot be uninstalled with `--no-stop`: launchd keeps its job alive, and a run cannot be ruled \
             out: launchd shows its job in state `waiting` with no process. Nothing was changed",
            false,
        ),
        (
            Error::AccountChangeHeld { id: id(), pin: pin() },
            "`nightly` cannot change its account now: its run records \
             (`C:\\ProgramData\\Goetia\\runs\\nightly\\pin-1.pin`) are held by a run that is starting, a run still going \
             after `uninstall --no-stop`, a `run` or `stop` of the task, or another program",
            false,
        ),
        (
            Error::RunRecordsHeld { id: id(), pin: pin() },
            "`nightly` cannot be installed now: the run records of the task uninstalled at that id \
             (`C:\\ProgramData\\Goetia\\runs\\nightly\\pin-1.pin`) are held by a run of it that is still going, or by \
             another program",
            false,
        ),
        (
            Error::RunRecordsTakenOver { id: id() },
            "an install of `nightly` took over its run records while this uninstall waited for them. The uninstall \
             ended there and left what the install made",
            false,
        ),
        (
            Error::RunStateUnknown { id: id() },
            "the manager does not say whether `nightly` is running, so `run` did not start it",
            true,
        ),
        (
            Error::RunNotStarted {
                id: id(),
                reason: "the unit is masked".to_string(),
            },
            "`nightly` did not run: the unit is masked",
            false,
        ),
        (
            Error::RunUnrecorded {
                id: id(),
                reason: "the journal has no exit".to_string(),
                hints: Vec::new(),
                source: None,
            },
            "the exit status of the run of `nightly` is not known: the journal has no exit",
            true,
        ),
    ];
    for (error, message, indeterminate) in cases {
        assert_eq!(error.to_string(), message);
        assert_eq!(error.is_indeterminate(), indeterminate, "{error:?}");
    }
}
