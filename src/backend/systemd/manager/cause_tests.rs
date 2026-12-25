//! The cause of a failed start, over a stated journal and stated answers of `systemctl show`, and real files. The codes
//! systemd gives are those of the integration tests.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use skuld::temp_dir;

use super::super::Systemd;
use super::super::journal::fake::Fake as Journal;
use super::super::systemctl::systemctl_tests::gate_then;
use super::super::task::task_tests::{fragment, manager};
use super::super::unit_log::unit_log_tests::{exited_with, failed, starting};
use crate::backend::Backend as _;
use crate::backend::client::fake::{Fake as Client, exited, reply};
use crate::error::{AccountKey, Error, Finding, StartAccount};
use crate::manager::{Budget, Step};
use crate::spec::{DaemonSpec, ServiceSpec, User};
use crate::testing::base_fields;

const NOBODY: &str = "goetia-no-such-user-xyz";

/// The service `x`, which runs `program` in `cwd` as an account that does not exist.
fn service(program: &str, cwd: &Path) -> DaemonSpec {
    let mut fields = base_fields("x", vec![program.to_string(), "--flag".to_string()]);
    fields.common.cwd = Some(cwd.to_path_buf());
    fields.common.user = User::Name(NOBODY.to_string());
    ServiceSpec::new(fields).map(DaemonSpec::from).expect("a service")
}

/// What `systemctl show` of 255 prints of a unit that runs `program` in `cwd`.
fn held(program: &str, cwd: &Path) -> String {
    format!(
        "Type=exec\nExecStart={{ path={program} ; argv[]={program} --flag ; ignore_errors=no ; start_time=[n/a] ; \
         stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }}\nWorkingDirectory={}\nRootDirectory=\nRootImage=\n\
         User={NOBODY}\n",
        cwd.display()
    )
}

/// What a start of `spec` ends with whose program systemd says exited with `status`, where `show` answers `held`. With no
/// `held`, `show` is not asked.
#[track_caller]
fn start(spec: &DaemonSpec, status: &str, held: Option<(i32, &str)>) -> Error {
    let refused = reply(
        &["start"],
        exited(
            1,
            "",
            "Enqueued anchor job 7 x.service/start.\nJob for x.service failed.\n",
        ),
    );
    let show = held.map(|(status, held)| reply(&["show"], exited(status, held, "")));
    let client: Client = gate_then([refused].into_iter().chain(show));
    let journal = Journal::new(Vec::new())
        .follows(vec![starting("Starting", "7", "ours"), failed("Failed")])
        .then_reads(vec![exited_with("ours", "ExecStart", status), failed("Failed")]);
    let mgr: Systemd = manager(&client, Client::new([]), journal);
    let mut held = mgr.reserve(&[Step::Start], Budget::DEFAULT).unwrap();
    let e = mgr
        .start(fragment(spec), Budget::DEFAULT, &mut held)
        .expect_err("the job failed");
    client.assert_spent(status);
    assert!(!e.is_indeterminate(), "{e:?}");
    assert!(e.log_tail().is_some(), "the journal's lines are kept: {e:?}");
    e
}

#[track_caller]
fn finding(e: &Error) -> Option<&Finding> {
    match e.cause() {
        Error::NotStarted {
            account: StartAccount::Manager(said),
            ..
        } => match &**said {
            Error::Diagnosed { finding, .. } => Some(finding),
            Error::Command { .. } => None,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

/// The path has a space, which is an ordinary path.
#[skuld::test]
fn the_cause_is_named_with_the_code_systemd_gave(#[fixture(temp_dir)] dir: &Path) {
    let program = dir.join("pro gram");
    fs::write(&program, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o644)).unwrap();
    let program = program.to_str().unwrap();
    let gone = dir.join("go ne");
    for (status, cwd, said) in [
        ("203", dir, format!("{program} is not executable. (exit code 203)")),
        (
            "200",
            &gone,
            format!("its `cwd` {} does not exist. (exit code 200)", gone.display()),
        ),
        (
            "217",
            dir,
            format!("user `{NOBODY}` was not found on this machine. (exit code 217)"),
        ),
    ] {
        let e = start(&service(program, cwd), status, Some((0, &held(program, cwd))));
        assert_eq!(e.report().to_string(), format!("`x` did not start: {said}"));
    }
}

/// systemd prints a path with its doubled slashes and `.` parts removed.
#[skuld::test]
fn a_path_is_compared_as_a_path(#[fixture(temp_dir)] dir: &Path) {
    let gone = dir.join("gone");
    let spelled = format!("{}/.//gone", dir.display());
    let e = start(
        &service(&spelled, dir),
        "203",
        Some((0, &held(gone.to_str().unwrap(), dir))),
    );
    assert_eq!(finding(&e), Some(&Finding::ProgramMissing { path: gone }));
}

/// A drop-in, a hand edit or a file that is not reloaded: systemd did not run what the spec says, so what is wrong with
/// that is not why the start failed. The start is then told as it is without a look.
#[skuld::test]
fn no_finding_where_systemd_runs_something_else(#[fixture(temp_dir)] dir: &Path) {
    let gone = dir.join("gone");
    let program = gone.to_str().unwrap();
    let spec = service(program, &gone);
    let as_written = held(program, &gone);
    let other = |from: &str, to: &str| {
        let text = as_written.replace(from, to);
        assert_ne!(text, as_written, "{from}");
        text
    };
    let cwd = format!("WorkingDirectory={}", gone.display());
    let user = format!("User={NOBODY}");
    let path = format!("path={program} ;");
    // Under another type, or while a post command runs, the program can have run and ended with the code itself.
    let oneshot = other("Type=exec", "Type=oneshot");
    let post = format!(
        "{as_written}ExecStartPost={{ path=/bin/true ; argv[]=/bin/true ; ignore_errors=no ; start_time=[n/a] ; \
         stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }}\n"
    );
    for (status, held) in [
        ("200", oneshot.clone()),
        ("203", oneshot.clone()),
        ("217", oneshot),
        ("203", post),
        ("203", other(&path, "path=/opt/other ;")),
        ("203", other(&path, &format!("path={program}er ;"))),
        // `;` can stand in a path.
        ("203", other(&path, &format!("path={program} ; b ;"))),
        ("200", other(&cwd, "WorkingDirectory=/opt/other")),
        ("200", other(&cwd, "WorkingDirectory=")),
        ("217", other(&user, "User=other")),
        ("217", other(&user, "User=")),
        ("203", other("RootDirectory=", "RootDirectory=/srv/tree")),
        ("200", other("RootDirectory=", "RootDirectory=/srv/tree")),
        ("217", other("RootImage=", "RootImage=/srv/tree.raw")),
    ] {
        let e = start(&spec, status, Some((0, &held)));
        assert_eq!(finding(&e), None, "{status}: {held}");
        assert!(e.report().to_string().contains("Job for x.service failed."), "{e:?}");
    }
    // As written, each has one.
    for status in ["200", "203", "217"] {
        assert!(
            finding(&start(&spec, status, Some((0, &as_written)))).is_some(),
            "{status}"
        );
    }
}

/// An interpreter's path is relative to the directory systemd started the program in, which a drop-in can set.
#[skuld::test]
fn a_relative_interpreter_is_looked_for_where_systemd_ran_the_program(#[fixture(temp_dir)] dir: &Path) {
    let program = dir.join("program");
    fs::write(&program, "#!interpreter\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let elsewhere = dir.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::copy("/bin/true", elsewhere.join("interpreter")).unwrap();
    let program = program.to_str().unwrap();
    let spec = service(program, dir);

    assert_eq!(
        finding(&start(&spec, "203", Some((0, &held(program, dir))))),
        Some(&Finding::InterpreterMissing {
            program: program.into(),
            interpreter: "interpreter".into()
        })
    );
    for cwd in [elsewhere.as_path(), Path::new("~")] {
        let e = start(&spec, "203", Some((0, &held(program, cwd))));
        assert_eq!(finding(&e), None, "{}", cwd.display());
    }
}

/// A number is a uid to systemd, also where the spec gives it as a name.
#[skuld::test]
fn a_number_is_looked_up_as_a_uid(#[fixture(temp_dir)] dir: &Path) {
    let mut fields = base_fields("x", vec!["/bin/true".to_string()]);
    fields.common.user = User::Name("4242424".to_string());
    fields.common.cwd = Some(dir.to_path_buf());
    let spec = ServiceSpec::new(fields).map(DaemonSpec::from).unwrap();
    let held = held("/bin/true", dir).replace(NOBODY, "4242424");
    let account = AccountKey::Uid(4_242_424);
    assert_eq!(
        finding(&start(&spec, "217", Some((0, &held)))),
        Some(&Finding::AccountNotFound { account })
    );
}

/// The refusal is the error, and not the failure to look.
#[skuld::test]
fn a_look_that_fails_or_has_nothing_to_look_at_leaves_the_refusal(#[fixture(temp_dir)] dir: &Path) {
    let gone = dir.join("gone");
    let spec = service(gone.to_str().unwrap(), dir);
    for held in [(1, ""), (0, "User=0\n")] {
        assert_eq!(finding(&start(&spec, "203", Some(held))), None, "{held:?}");
    }
    // 1 is a program's own code: systemd is asked nothing.
    assert_eq!(finding(&start(&spec, "1", None)), None);
}
