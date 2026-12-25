//! What a person reads of each error: the line with its lead, and the hints under it.

use std::path::PathBuf;
use std::time::Duration;

use super::printed;
use crate::cli::messages::{About, Verb};
use crate::error::error_tests::os;
use crate::error::{
    Error, FolderRole, LogRefusal, MissingLogFolder, Occupant, OwnFolderFound, OwnFolderKind, OwnFolderRemedy,
    PromptAbsence, PutBackFound, RecordHolder, RunReading,
};
use crate::manager::Budget;
use crate::manager::budget::{process_timed_out, timed_out};
use crate::shim::HostCommand;
use crate::spec::DaemonKind;

/// Each error of an install of `x`, and what is printed after `[ERROR] `.
fn assert_printed(rows: Vec<(Error, &str)>) {
    for (e, text) in rows {
        let about = About::new("x", Verb::Install);
        assert_eq!(printed(Some(about), &e), format!("[ERROR] {text}\n"), "{e:?}");
    }
}

fn id() -> String {
    "x".to_string()
}

#[skuld::test]
fn what_is_at_the_id() {
    assert_printed(vec![
        (Error::NotInstalled { id: id() }, "`x` is not installed."),
        (
            Error::ConcurrentChange {
                id: id(),
                path: Some("/p".into()),
            },
            "`x` changed after goetia read it at /p, so goetia did nothing further.\n\
             Hint: Run the command again.",
        ),
        (
            Error::QuarantineStranded {
                id: id(),
                quarantine: "/q".into(),
                occupied: "/p".into(),
            },
            "The original unit file of `x` is at /q and cannot go back: another file is at /p.\n\
             Hint: Compare the two files, leave the right one at /p and delete the other.",
        ),
        (
            Error::AmbiguousInstall {
                id: id(),
                paths: ["/a".into(), "/b".into()],
            },
            "`x` has a plist in both /a and /b.\n\
             Hint: Remove one of them, then run the command again.",
        ),
        (
            Error::Foreign {
                id: id(),
                recovery: crate::decide::foreign_recovery("x"),
            },
            "`x` exists but is not managed by goetia.\n\
             Hint: Remove or rename the existing `x` with the platform's own service manager (systemctl, launchctl or \
             services.msc), then install again.",
        ),
        (
            Error::Foreign {
                id: id(),
                recovery: crate::decide::Recovery {
                    note: Some("`/x.timer` is not goetia's, and a task needs that name for its schedule".to_string()),
                    hint: "Remove or rename `/x.timer`, then run the command again".into(),
                },
            },
            "`x` exists but is not managed by goetia. `/x.timer` is not goetia's, and a task needs that name for its \
             schedule.\n\
             Hint: Remove or rename `/x.timer`, then run the command again.",
        ),
        (
            Error::AlreadyExists { path: "/p".into() },
            "Failed to install `x`: the file /p already exists (this should never happen)",
        ),
        (
            Error::PutBackBlocked {
                path: "/p".into(),
                found: PutBackFound::Gone,
            },
            "Failed to install `x`: the plist /p no longer exists.",
        ),
        (
            Error::PutBackBlocked {
                path: "/p".into(),
                found: PutBackFound::Replaced,
            },
            "Failed to install `x`: the plist /p no longer holds what install wrote.",
        ),
    ]);
}

#[skuld::test]
fn what_a_loaded_launchd_job_prevents() {
    let blocked = || {
        Some(Box::new(Error::PutBackBlocked {
            path: "/p".into(),
            found: PutBackFound::Gone,
        }))
    };
    assert_printed(vec![
        (
            Error::LoadedJob {
                id: id(),
                kind: DaemonKind::Service,
            },
            "`x` is loaded in launchd, which cannot update a loaded job. The installed plist is unchanged.\n\
             Hint: Run `goetia daemon stop x`, also if it is not running, then install again and start it.",
        ),
        (
            Error::LoadedJob {
                id: id(),
                kind: DaemonKind::Task,
            },
            "`x` has a run in flight, and launchd cannot replace its plist under one. The installed plists are \
             unchanged.\n\
             Hint: Run `goetia daemon stop x`, then install again.",
        ),
        (
            Error::LoadedJobInDoubt {
                id: id(),
                restore_failed: None,
            },
            "`x` was loaded in launchd while its plist was written, so goetia cannot tell whether a loaded job holds \
             the old definition or the new one. The plist is back as it was before this install, so the change is not \
             installed.\n\
             Hint: If `x` is installed, run `goetia daemon stop x` first. Then install again and start it.",
        ),
        (
            Error::LoadedJobInDoubt {
                id: id(),
                restore_failed: blocked(),
            },
            "`x` was loaded in launchd while its plist was written, so goetia cannot tell whether a loaded job holds \
             the old definition or the new one. The plist could not be put back as it was before this install: the \
             plist /p no longer exists.\n\
             Hint: Check what is on disk first. If `x` is installed, run `goetia daemon stop x`. Then install again \
             and start it.",
        ),
        (
            Error::LoadedStateInDoubt {
                id: id(),
                read_failed: Box::new(os("read", "/r", "denied")),
                restore_failed: None,
            },
            "`x`'s plist was written, but whether launchd has its job loaded could not be read (failed to read /r: \
             denied), so goetia cannot tell whether a loaded job holds the old definition or the new one. The plist is \
             back as it was before this install, so the change is not installed.\n\
             Hint: If `x` is installed, run `goetia daemon stop x` first. Then install again and start it.",
        ),
        (
            Error::StaleJobBootedOut {
                id: id(),
                path: "/p".into(),
                found: Occupant::File,
            },
            "A loaded job of `x` was booted out, but a file appeared at /p before the plist could be created, so `x` \
             is not installed.\n\
             Hint: Install again.",
        ),
        (
            Error::KeptAlive {
                id: id(),
                run: RunReading::InFlight,
            },
            "`x` cannot be uninstalled with `--no-stop`: launchd keeps its job alive, and it has a run in flight. \
             Nothing was changed.\n\
             Hint: Uninstall it without `--no-stop`, from a process outside the job.",
        ),
        (
            Error::KeptAlive {
                id: id(),
                run: RunReading::NotRuledOut("no `state` line".to_string()),
            },
            "`x` cannot be uninstalled with `--no-stop`: launchd keeps its job alive, and a run cannot be ruled out: \
             no `state` line. Nothing was changed.\n\
             Hint: Uninstall it without `--no-stop`, from a process outside the job.",
        ),
    ]);
}

#[skuld::test]
fn what_a_password_needs() {
    let required = |absence| Error::PasswordRequired {
        account: r".\svc".to_string(),
        kind: DaemonKind::Service,
        absence,
    };
    for (absence, ending) in [
        (PromptAbsence::NoPrompt, ""),
        (PromptAbsence::DeclinedWithoutConsole, ""),
        (
            PromptAbsence::Declined,
            ", or run it without `--no-interactive` to be asked for it",
        ),
        (
            PromptAbsence::NoConsole,
            ", or run it from a console to be asked for it",
        ),
        (
            PromptAbsence::StderrRedirected,
            ", or run it without redirecting stderr to be asked for it",
        ),
        (
            PromptAbsence::NoConsoleAndStderrRedirected,
            ", or run it from a console without redirecting stderr to be asked for it",
        ),
        (
            PromptAbsence::NoConsoleWindow,
            ", or run it in a console window, or with `--interactive`, to be asked for it",
        ),
    ] {
        assert_eq!(
            printed(Some(About::new("x", Verb::Install)), &required(absence)),
            format!(
                "[ERROR] Failed to install `x`: service account `.\\svc` needs a password.\n\
                 Hint: Set GOETIA_SERVICE_PASSWORD and run the command again{ending}.\n"
            ),
            "{absence:?}"
        );
    }
}

#[skuld::test]
fn what_is_wrong_with_a_folder() {
    let path = || PathBuf::from("/p");
    let log = |refused| Error::FolderUnsafe {
        path: path(),
        account: r"CORP\bob".to_string(),
        right: "change",
        role: Box::new(FolderRole::DaemonLog {
            daemon: "frpc".to_string(),
            refused,
        }),
    };
    assert_printed(vec![
        (
            Error::Reservation {
                id: Some(id()),
                source: std::io::Error::other("no threads"),
            },
            "Failed to install `x`: no thread or temporary file could be made for a request, so none was sent: no \
             threads",
        ),
        (
            Error::NotADirectory { path: path() },
            "Failed to install `x`: the path /p is not a directory, so it cannot be a daemon's cwd or log directory.",
        ),
        (
            Error::FolderUnsafe {
                path: path(),
                account: r"CORP\bob".to_string(),
                right: "change",
                role: Box::new(FolderRole::Shim),
            },
            "Failed to install `x`: refusing to use /p: CORP\\bob can change it, so it could replace what goetia keeps \
             in it.\n\
             Hint: Fix the permissions of /p.",
        ),
        (
            log(LogRefusal::Permissions),
            "Failed to install `x`: refusing to use /p: CORP\\bob can change it, so it could point the log of the \
             daemon, which runs as frpc, at any file frpc can write.\n\
             Hint: Name a `logs:` path in a folder of its own that does not exist yet (install prints the commands \
             that make it), in folders that account cannot change.\n\
             Hint: Or remove `logs:` to use goetia's own log.",
        ),
        (
            log(LogRefusal::Volume),
            "Failed to install `x`: refusing to use /p: CORP\\bob can change it, so it could point the log of the \
             daemon, which runs as frpc, at any file frpc can write.\n\
             Hint: Put `logs:` on an NTFS volume, which keeps permissions.\n\
             Hint: Or remove `logs:` to use goetia's own log.",
        ),
        (
            Error::FolderNotAsMade {
                path: path(),
                found: Box::new(OwnFolderFound::Folder {
                    differences: vec!["owner: a; goetia sets b".to_string(), "missing: c (d)".to_string()],
                    remedy: OwnFolderRemedy::TakeOver {
                        command: "mend /p".to_string(),
                    },
                }),
            },
            "Failed to install `x`: refusing /p: its owner or permissions are not those goetia gives the folder. What \
             differs:\n    - owner: a; goetia sets b\n    - missing: c (d)\n\
             Hint: An older goetia may have made the folder this way, or somebody changed it. First make sure the \
             folder has not been tampered with: that it is still a folder and not a link, and that nothing is in it \
             that you do not expect.\n\
             Hint: Then run this command in an elevated Command Prompt or PowerShell. Until it is done, other accounts \
             may still be able to change the folder, so look again after it, and only then run the goetia command \
             again. The command gives the folder goetia's owner and permissions, and keeps the logs and records in \
             it:\n    mend /p",
        ),
        (
            Error::FolderNotAsJudged {
                path: path(),
                judged: "/j".into(),
            },
            "Failed to install `x`: refusing to make a folder in /p: it, or a link on the way to it, changed since \
             goetia checked it (/j)\n\
             Hint: Install again to check it as it is now.",
        ),
        (
            Error::OwnFolderLink {
                path: path(),
                kind: OwnFolderKind::Runs,
            },
            "Failed to install `x`: refusing to make a folder in /p: it is a link, which goetia did not make.\n\
             Hint: Delete the link and install every task again.",
        ),
        (
            Error::OwnFolderLink {
                path: path(),
                kind: OwnFolderKind::JustMade,
            },
            "Failed to install `x`: refusing to make a folder in /p: it is a link, which goetia did not make.\n\
             Hint: Delete the link and run the command again.",
        ),
        (
            Error::RecordsDirLink { path: path() },
            "Failed to install `x`: the records folder /p is a link, which goetia did not make.\n\
             Hint: Uninstall the task, which removes the link.",
        ),
    ]);
}

/// The commands are lines of their own under the hint they belong to, and the next hint starts a line.
#[skuld::test]
fn a_missing_log_folder_prints_the_commands_under_its_hint() {
    let missing = || {
        Error::LogFolderMissing(Box::new(MissingLogFolder {
            daemon: id(),
            log: r"C:\logs\x\x.log".into(),
            missing: r"C:\logs".into(),
            account: "frpc".to_string(),
            statements: vec!["mkdir a".to_string(), "mkdir b".to_string()],
        }))
    };
    let fact =
        r"`logs: C:\logs\x\x.log` of `x` is in a folder that does not exist (C:\logs), and goetia does not make it";
    let make = "Make it so that only administrators and frpc can change it. Run these lines in an elevated Windows \
                PowerShell, then install again:\n    mkdir a\n    mkdir b";
    assert_eq!(
        printed(Some(About::new("x", Verb::Install)), &missing()),
        format!("[ERROR] {fact}.\nHint: {make}\nHint: Or remove `logs:` to use goetia's own log.\n")
    );
    assert_eq!(missing().to_string(), fact);
    assert_eq!(
        missing().report().to_string(),
        format!("{fact}. {make}\nOr remove `logs:` to use goetia's own log")
    );
}

#[skuld::test]
fn what_is_wrong_with_a_service_host() {
    let path = || PathBuf::from(r"C:\s.exe");
    let host = |exe: &str| {
        Box::new(HostCommand {
            exe: exe.into(),
            args: vec!["run".to_string()],
        })
    };
    assert_printed(vec![
        (
            Error::ShimMarkerMissing { path: path() },
            "Failed to install `x`: the program C:\\s.exe is not a goetia service host: it carries no version marker.\n\
             Hint: Build it with `goetia::shim::main()`.",
        ),
        (
            Error::ShimMarkerVersion {
                path: path(),
                found: "1.0".to_string(),
                expected: "2.0".to_string(),
            },
            "Failed to install `x`: the service host C:\\s.exe is of version 1.0, and this goetia is version 2.0.\n\
             Hint: Build the host again with this version.",
        ),
        (
            Error::ShimHostMismatch {
                rendered: host("/a"),
                provided: host("/b"),
            },
            "Failed to install `x`: the service host this install rendered is /a [\"run\"], but the provider placed /b \
             [\"run\"]. Nothing was registered.\n\
             Hint: Run the install again: the host may have changed while this one waited for the lock.\n\
             Hint: If it happens again, the provider's `preview` and `provide` disagree.",
        ),
        (
            Error::ShimHostLink { path: path() },
            "Failed to install `x`: refusing the service host C:\\s.exe: it is a link.\n\
             Hint: Register the file it leads to.",
        ),
        (
            Error::SiblingShimMissing { path: path() },
            "Failed to install `x`: the stock shim C:\\s.exe is missing.\n\
             Hint: Put goetia-shim.exe beside goetia.exe.",
        ),
        (
            Error::ShimLockForeign {
                account: r"CORP\bob".to_string(),
            },
            "Failed to install `x`: the install lock `Global\\goetia-shim` is owned by CORP\\bob, which goetia does \
             not trust.\n\
             Hint: End that account's processes that have the lock open.",
        ),
        (
            Error::ShimLockDenied {
                owner: Some(r"CORP\bob".to_string()),
            },
            "Failed to install `x`: the install lock `Global\\goetia-shim`, owned by CORP\\bob, could not be opened, \
             although goetia has Administrator rights: the lock's permissions, or this process's integrity level or \
             privileges, refuse it.\n\
             Hint: If the lock is someone else's, end the processes that have it open.",
        ),
        (
            Error::ShimLockDenied { owner: None },
            "Failed to install `x`: the install lock `Global\\goetia-shim` could not be opened, although goetia has \
             Administrator rights: the lock's permissions, or this process's integrity level or privileges, refuse \
             it. Its owner could not be read.\n\
             Hint: If the lock is someone else's, end the processes that have it open.",
        ),
    ]);
}

#[skuld::test]
fn what_is_wrong_with_a_definition() {
    assert_printed(vec![
        (
            Error::StopActionUnreadable {
                id: id(),
                source: Box::new(Error::blob("no payload")),
            },
            "Failed to install `x`: nothing was sent: how long to wait comes from the daemon's `stop-action`, which \
             could not be read from its installed definition: goetia's metadata cannot be used: no payload.\n\
             Hint: Pass `--timeout <duration>` or `--no-timeout` to name the wait yourself.",
        ),
        (
            Error::Invalid {
                daemon: id(),
                message: "field `command` is empty".to_string(),
                hints: Vec::new(),
                source: None,
            },
            "`x`: field `command` is empty.",
        ),
        (
            Error::blob("no payload"),
            "Failed to install `x`: goetia's metadata cannot be used: no payload.",
        ),
    ]);

    let unparsed = yaml_serde::from_str::<yaml_serde::Value>("a: [").unwrap_err();
    let said = unparsed.to_string();
    assert_eq!(
        printed(None, &Error::Yaml(unparsed)),
        format!("[ERROR] The manifest is not valid: {said}\n")
    );
}

#[skuld::test]
fn what_a_run_in_the_way_prevents() {
    assert_printed(vec![
        (
            Error::NotATask { id: id() },
            "`x` is a service, and `run` applies only to a task.",
        ),
        (
            Error::AlreadyRunning { id: id() },
            "`x` is already running, and `run` needs an idle task.\n\
             Hint: Run `goetia daemon stop x` to end that run.",
        ),
        (
            Error::StillRunning { id: id(), pid: 7 },
            "`x` still has the run that was asked to stop (process 7), so no start was issued.\n\
             Hint: Run `goetia daemon start x` once it has exited.\n\
             Hint: Or run `goetia daemon restart x` without `--timeout 0`, which waits for the exit.",
        ),
        (
            Error::RetypeRunning {
                id: id(),
                old: DaemonKind::Service,
            },
            "`x` is running as a service, and changing it to a task removes it first.\n\
             Hint: Run `goetia daemon stop x`, then install again.",
        ),
        (
            Error::MarkedForDeletion {
                id: id(),
                kept_by: RecordHolder::Service,
            },
            "`x` is being deleted and goes once it stops.\n\
             Hint: Run `goetia daemon stop x`, then install again.",
        ),
        (
            Error::MarkedForDeletion {
                id: id(),
                kept_by: RecordHolder::Handle,
            },
            "The deleted Windows service `x` was still held open by a program after 10s; nothing was installed or \
             removed.\n\
             Hint: Close the Services console or any other tool that watches services, then install again.",
        ),
        (
            Error::AccountChangeRunning { id: id() },
            "`x` is running, and installing it as another account removes the running task first.\n\
             Hint: Run `goetia daemon stop x`, then install again.",
        ),
        (
            Error::AccountChangeHeld {
                id: id(),
                pin: "/p".into(),
            },
            "`x` cannot change its account now: its run records (`/p`) are held by a run that is starting, a run still \
             going after `uninstall --no-stop`, a `run` or `stop` of the task, or another program.\n\
             Hint: Wait for that to end, then install again.",
        ),
        (
            Error::RunRecordsHeld {
                id: id(),
                pin: "/p".into(),
            },
            "`x` cannot be installed now: the run records of the task uninstalled at that id (`/p`) are held by a run \
             of it that is still going, or by another program.\n\
             Hint: Wait for that to end, then install again.",
        ),
        (
            Error::RunRecordsTakenOver { id: id() },
            "An install of `x` took over its run records while this uninstall waited for them. The uninstall ended \
             there and left what the install made.",
        ),
        (
            Error::StandinBlocked {
                id: id(),
                path: "/p".into(),
            },
            "`x` cannot be uninstalled with `--no-stop`: `/p` is not goetia's, and a run that is left needs that path.\n\
             Hint: Remove the file, or uninstall without `--no-stop`.",
        ),
        (
            Error::RunUnrecorded {
                id: id(),
                reason: "the kernel did not report it".to_string(),
                hints: Vec::new(),
                source: None,
            },
            "The exit status of the run of `x` is not known: the kernel did not report it.",
        ),
        (
            Error::Unestablished {
                id: id(),
                refused: Box::new(os("read", "/p", "denied")),
            },
            "`x` was not restarted, and whether it still runs is not known: the stop was issued without waiting for \
             it, and the start that followed was refused: failed to read /p: denied\n\
             Hint: Run `goetia daemon status x` to see its state.",
        ),
    ]);
}

#[skuld::test]
fn what_a_wait_that_ran_out_says() {
    let ten = Budget::Bounded(Duration::from_secs(10));
    let failed = std::sync::Arc::new(std::io::Error::other("no such handle"));
    assert_printed(vec![
        (
            timed_out("x", "running", ten),
            "`x` did not report running within 10s. The request was not cancelled, so it may still get there.\n\
             Hint: Run `goetia daemon status x` to see its state.\n\
             Hint: Wait longer with `--timeout <duration>` or `--no-timeout`.",
        ),
        (
            process_timed_out("x", 7, ten, None),
            "`x` is stopped, but its process 7 had not exited within 10s. The files it runs stay in use until it \
             exits.\n\
             Hint: Wait until process 7 has exited before you replace the files it runs. To have `goetia daemon stop x` wait longer \
             next time, pass `--timeout <duration>` or `--no-timeout`.",
        ),
        (
            process_timed_out("x", 7, ten, Some(failed)),
            "`x` is stopped, but its process 7 had not exited within 10s, and terminating it failed: no such handle. \
             The files it runs stay in use until it exits.\n\
             Hint: Wait until process 7 has exited before you replace the files it runs. To have `goetia daemon stop x` wait longer \
             next time, pass `--timeout <duration>` or `--no-timeout`.",
        ),
    ]);
}

#[skuld::test]
fn what_the_machine_must_offer() {
    assert_printed(vec![
        (
            Error::TaskContradiction {
                task: r"\goetia\x".to_string(),
                update: true,
            },
            "Failed to install `x`: Task Scheduler shows the task `\\goetia\\x`, but says it does not exist when asked \
             to update it.\n\
             Hint: Run the command again.",
        ),
        (
            Error::ElevationRequired {
                what: "opening the install lock".to_string(),
            },
            "Failed to install `x`: opening the install lock needs root or Administrator rights.",
        ),
    ]);
}
