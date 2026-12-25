//! The cause of a failed start, over a stated journal and stated answers of `systemctl show` and `getent`. The unit file
//! is real, so the tests that start a service join the `systemd_group` fixture. That systemd gives these codes is for the
//! integration tests to show.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

use skuld::temp_dir;

use super::super::Systemd;
use super::super::busctl::Busctl;
use super::super::getent::Getent;
use super::super::journal::fake::Fake as Journal;
use super::super::systemctl::systemctl_tests::{booted, booted_elsewhere, gate_then};
use super::super::systemctl::{Host, Systemctl};
use super::super::task::task_tests::fragment;
use super::super::unit_log::unit_log_tests::{exited_with, failed, starting};
use super::*;
use crate::backend::Backend as _;
use crate::backend::bounded::Finished;
use crate::backend::client::fake::{Entry, Fake as Client, RoleKind, exited, reply};
use crate::error::{AccountKey, Error, Finding, StartAccount};
use crate::manager::conformance::fresh_id;
use crate::manager::{Budget, Step};
use crate::spec::{AccountId, DaemonSpec, ServiceSpec, User};
use crate::testing::base_fields;
use crate::testing::cleanup::FileGuard;
use crate::testing::groups::{Group, systemd_group};

const NOBODY: &str = "goetia-no-such-user-xyz";
const FEDORA: &str = "/usr/lib/systemd/system/service.d/10-timeout-abort.conf";

/// A service of an id no other has, which runs `program` in `cwd` as `user`.
fn service(program: &Path, cwd: &Path, user: User) -> DaemonSpec {
    let program = program.to_str().expect("a UTF-8 path").to_string();
    let mut fields = base_fields(&fresh_id("systemd"), vec![program, "--flag".to_string()]);
    fields.common.cwd = Some(cwd.to_path_buf());
    fields.common.user = user;
    ServiceSpec::new(fields).map(DaemonSpec::from).expect("a service")
}

fn nobody() -> User {
    User::Name(NOBODY.to_string())
}

/// What `systemctl show` of 255 says of the unit whose file is at `path`.
fn shown(path: &str, dropins: &str, reload: &str) -> String {
    format!("FragmentPath={path}\nDropInPaths={dropins}\nNeedDaemonReload={reload}\n")
}

/// The unit file goetia writes for `spec`.
fn unit_file(spec: &DaemonSpec) -> (std::path::PathBuf, String) {
    let id = spec.common().id.as_str();
    let text = task::regenerate(spec, &fragment(spec))
        .expect("a spec that renders")
        .service;
    (unit_path(id, UnitKind::Service), text)
}

/// [`shown`] of a unit that is loaded as `spec`'s file says.
fn as_written(spec: &DaemonSpec) -> String {
    shown(&unit_file(spec).0.display().to_string(), "", "no")
}

/// What a start of `spec` ends with whose program systemd says exited with `status`, on `host`. `show` answers `shown`,
/// as `then` acts, and `getent` answers `lookup`; what is `None` is not asked.
#[track_caller]
fn start_on(host: fn() -> Host, spec: &DaemonSpec, status: &str, show: Option<Entry>, lookup: Option<i32>) -> Error {
    let id = spec.common().id.as_str();
    let refused = reply(
        &["start"],
        exited(
            1,
            "",
            &format!("Enqueued anchor job 7 {id}.service/start.\nJob for {id}.service failed.\n"),
        ),
    );
    let client: Client = gate_then([refused].into_iter().chain(show));
    let getent = Client::new(lookup.map(|code| reply(&["passwd", "--"], exited(code, "", ""))));
    let journal = Journal::new(Vec::new())
        .follows(vec![starting("Starting", "7", "ours"), failed("Failed")])
        .then_reads(vec![exited_with("ours", "ExecStart", status), failed("Failed")]);
    let mgr = Systemd::with_seams(
        Systemctl::new(Box::new(client.clone()), host),
        Busctl::new(Box::new(Client::new([])), host),
        Arc::new(journal),
        Getent::new(Box::new(getent.clone())),
    );
    let mut held = mgr.reserve(&[Step::Start], Budget::Unbounded).unwrap();
    let e = mgr
        .start(fragment(spec), Budget::Unbounded, &mut held)
        .expect_err("the job failed");
    client.assert_spent(status);
    getent.assert_spent(status);
    // The start waits as long as it takes, and the look for its cause does not.
    for (call, wait) in client.calls().iter().zip(client.waits()) {
        if call.iter().any(|arg| arg.contains("DropInPaths")) {
            assert_eq!((wait.role, wait.bounded), (RoleKind::UncountedQuery, true));
        }
    }
    assert!(!e.is_indeterminate(), "{e:?}");
    assert!(e.log_tail().is_some(), "the journal's lines are kept: {e:?}");
    e
}

/// [`start_on`] a booted host, of a service whose unit file is as goetia writes it.
#[track_caller]
fn start(spec: &DaemonSpec, status: &str, show: Option<&str>, lookup: Option<i32>) -> Error {
    let (path, text) = unit_file(spec);
    let _file = FileGuard::new(path.clone());
    fs::write(&path, text).expect("write the unit file");
    let show = show.map(|text| reply(&["show"], exited(0, text, "")));
    start_on(booted, spec, status, show, lookup)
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

/// The path has a space.
#[skuld::test]
fn the_cause_is_named_with_the_code_systemd_gave(
    #[fixture(systemd_group)] _group: &Group,
    #[fixture(temp_dir)] dir: &Path,
) {
    let program = dir.join("pro gram");
    fs::write(&program, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o644)).unwrap();
    let gone = dir.join("go ne");
    for (status, cwd, lookup, said) in [
        (
            "203",
            dir,
            None,
            format!("{} is not executable. (exit code 203)", program.display()),
        ),
        (
            "200",
            &gone,
            None,
            format!("its `cwd` {} does not exist. (exit code 200)", gone.display()),
        ),
        (
            "217",
            dir,
            Some(2),
            format!("user `{NOBODY}` was not found on this machine. (exit code 217)"),
        ),
    ] {
        let spec = service(&program, cwd, nobody());
        let e = start(&spec, status, Some(&as_written(&spec)), lookup);
        let id = spec.common().id.as_str();
        assert_eq!(e.report().to_string(), format!("`{id}` did not start: {said}"));
    }
}

/// Where systemd ran something that goetia did not write, what is wrong with the spec's values is not why the start
/// failed. The start is then told as it is: nothing is looked at.
#[skuld::test]
fn no_finding_where_systemd_runs_something_else(
    #[fixture(systemd_group)] _group: &Group,
    #[fixture(temp_dir)] dir: &Path,
) {
    let gone = dir.join("gone");
    let spec = service(&gone, &gone, nobody());
    let (path, text) = unit_file(&spec);
    let path = path.display().to_string();
    let _file = FileGuard::new(path.clone().into());
    let changed = text.replacen("[Service]\n", "[Service]\nMemoryMax=8G\n", 1);
    assert_ne!(changed, text);
    let write = |path: &str, text: &str| fs::write(path, text).expect("write the unit file");
    let answer = |text: &str| reply(&["show"], exited(0, text, ""));

    for (status, lookup) in [("200", None), ("203", None), ("217", Some(2))] {
        // As written, each has a cause. Fedora's drop-in takes it from none.
        write(&path, &text);
        for dropins in ["", FEDORA] {
            let e = start_on(
                booted,
                &spec,
                status,
                Some(answer(&shown(&path, dropins, "no"))),
                lookup,
            );
            assert!(finding(&e).is_some(), "{status}, {dropins}");
        }

        let other = shown("/run/systemd/transient/x.service", "", "no");
        let e = start_on(booted, &spec, status, Some(answer(&other)), None);
        assert_eq!(finding(&e), None, "{status}");
        assert!(e.report().to_string().contains(".service failed."), "{e:?}");

        // The file is read after systemd's answer: here it is written, or removed, as systemd gives that.
        let (at, new) = (path.clone(), changed.clone());
        let show = answer(&shown(&path, "", "no")).then(move || fs::write(at, new).expect("change the unit file"));
        assert_eq!(
            finding(&start_on(booted, &spec, status, Some(show), None)),
            None,
            "{status}"
        );
        let at = path.clone();
        let show = answer(&shown(&path, "", "no")).then(move || fs::remove_file(at).expect("remove the unit file"));
        assert_eq!(
            finding(&start_on(booted, &spec, status, Some(show), None)),
            None,
            "{status}"
        );

        // systemd is not asked where a path may be another file to it.
        write(&path, &text);
        let e = start_on(booted_elsewhere, &spec, status, None, None);
        assert_eq!(finding(&e), None, "{status}");
    }
}

/// What systemd says of a unit that is goetia's file for `x` and nothing else.
#[skuld::test]
fn a_unit_is_goetias_file_alone_only_with_no_drop_in_but_a_packages_for_all() {
    let own = "/etc/systemd/system/x.service";
    for (path, dropins, reload, is) in [
        (own, "", "no", true),
        (own, FEDORA, "no", true),
        (
            own,
            &format!("{FEDORA} /usr/lib/systemd/system/service.d/20-b.conf"),
            "no",
            true,
        ),
        ("", "", "no", false),
        ("/etc/systemd/system.control/x.service", "", "no", false),
        ("/usr/lib/systemd/system/x.service", "", "no", false),
        ("/etc/systemd/system/y.service", "", "no", false),
        (own, "", "yes", false),
        (own, FEDORA, "yes", false),
        (own, "/etc/systemd/system/x.service.d/override.conf", "no", false),
        (own, "/etc/systemd/system/service.d/all.conf", "no", false),
        // What LXC's generator writes.
        (own, "/run/systemd/system/service.d/zzz-lxc-service.conf", "no", false),
        (own, "/usr/lib/systemd/system/x.service.d/a.conf", "no", false),
        (own, "/usr/lib/systemd/system/service.d.conf", "no", false),
        (
            own,
            &format!("{FEDORA} /etc/systemd/system/x.service.d/a.conf"),
            "no",
            false,
        ),
        (
            own,
            &format!("{FEDORA} \"/etc/systemd/system/x.service.d/a b.conf\""),
            "no",
            false,
        ),
        (own, "\"/usr/lib/systemd/system/service.d/a b.conf\"", "no", false),
    ] {
        let text = shown(path, dropins, reload);
        let loaded: BTreeMap<String, String> = text
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(property, value)| (property.to_string(), value.to_string()))
            .collect();
        assert_eq!(Loaded(&loaded).is_file_of("x"), is, "{text}");
    }
    assert!(!Loaded(&BTreeMap::new()).is_file_of("x"));
}

/// An interpreter's path is relative to the directory systemd started the program in.
#[skuld::test]
fn a_relative_interpreter_is_looked_for_in_the_cwd(
    #[fixture(systemd_group)] _group: &Group,
    #[fixture(temp_dir)] dir: &Path,
) {
    let program = dir.join("program");
    fs::write(&program, "#!interpreter\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let spec = service(&program, dir, nobody());
    assert_eq!(
        finding(&start(&spec, "203", Some(&as_written(&spec)), None)),
        Some(&Finding::InterpreterMissing {
            program,
            interpreter: "interpreter".into()
        })
    );
}

/// `getent` is asked for the account, a uid where the spec gives a number. Only its "not found" is a cause.
#[skuld::test]
fn an_account_is_missing_where_getent_says_so(
    #[fixture(systemd_group)] _group: &Group,
    #[fixture(temp_dir)] dir: &Path,
) {
    let uid = 4_242_424;
    for (user, account) in [
        (nobody(), AccountKey::Name(NOBODY.to_string())),
        (User::Name(uid.to_string()), AccountKey::Uid(uid)),
        (User::Id(AccountId::Uid(uid)), AccountKey::Uid(uid)),
    ] {
        let spec = service(Path::new("/bin/true"), dir, user);
        for (code, found) in [(2, false), (0, true), (1, true)] {
            let e = start(&spec, "217", Some(&as_written(&spec)), Some(code));
            let account = account.clone();
            let expected = (!found).then_some(Finding::AccountNotFound { account });
            assert_eq!(finding(&e), expected.as_ref(), "{code}");
        }
    }
}

/// The refusal is the error, and not the failure to look.
#[skuld::test]
fn a_look_that_fails_or_has_nothing_to_look_at_leaves_the_refusal(
    #[fixture(systemd_group)] _group: &Group,
    #[fixture(temp_dir)] dir: &Path,
) {
    let spec = service(&dir.join("gone"), dir, nobody());
    let (path, text) = unit_file(&spec);
    let _file = FileGuard::new(path.clone());
    fs::write(&path, text).expect("write the unit file");
    for answer in [exited(1, "", ""), exited(0, "FragmentPath=\n", ""), Finished::Expired] {
        let said = format!("{answer:?}");
        let e = start_on(booted, &spec, "203", Some(reply(&["show"], answer)), None);
        assert_eq!(finding(&e), None, "{said}");
    }
    // 1 is a program's own code: systemd is asked nothing.
    assert_eq!(finding(&start_on(booted, &spec, "1", None, None)), None);
}
