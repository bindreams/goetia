//! What `getent` is asked and what each of its answers means, over stated replies, and over real children for what only a
//! process can do.

use std::path::Path;
use std::time::Duration;

use skuld::temp_dir;

use super::*;
use crate::backend::client::ClientError;
use crate::backend::client::fake::{Fake, RoleKind, Waited, exited, fail, reply};
use crate::manager::Budget;
use crate::spec::AccountId;

fn soon() -> Deadline {
    Budget::DEFAULT.start()
}

fn name(name: &str) -> User {
    User::Name(name.to_string())
}

#[skuld::test]
fn only_exit_2_says_that_there_was_no_account() {
    let ghost = || Some(AccountKey::Name("ghost".to_string()));
    let not_run = || ClientError::NotRun(std::io::Error::from(std::io::ErrorKind::NotFound).into());
    for (answer, missing) in [
        (reply(&[], exited(2, "", "")), ghost()),
        (reply(&[], exited(0, "ghost:x:7:7::/:/bin/sh\n", "")), None),
        (reply(&[], exited(1, "", "")), None),
        (reply(&[], exited(3, "", "")), None),
        (reply(&[], exited(127, "", "")), None),
        (reply(&[], Finished::Expired), None),
        (fail(&[], not_run()), None),
    ] {
        let fake = Fake::new([answer]);
        let getent = Getent::new(Box::new(fake.clone()));

        assert_eq!(getent.missing(&name("ghost"), soon()), missing);

        assert_eq!(fake.calls(), [["passwd", "--", "ghost"]]);
        let bounded = Waited {
            role: RoleKind::UncountedQuery,
            bounded: true,
        };
        assert_eq!(fake.waits(), [bounded]);
    }
}

/// systemd takes only a number's plain spelling for a uid, and `getent` each that C does. What the two read differently
/// is not looked up, nor is root.
#[skuld::test]
fn a_user_is_looked_up_only_as_systemd_reads_it() {
    for (user, key) in [
        (name("ghost"), Some("ghost")),
        (name("-ghost"), Some("-ghost")),
        (name("7up"), Some("7up")),
        (name("4242424"), Some("4242424")),
        (User::Id(AccountId::Uid(4_242_424)), Some("4242424")),
        (name("007"), None),
        (name("+7"), None),
        (name("-7"), None),
        (name(" 7"), None),
        (name("99999999999"), None),
        (User::Root, None),
        (User::Id(AccountId::Sid("S-1-5-18".to_string())), None),
    ] {
        let fake = Fake::new(key.map(|key| reply(&["passwd", "--", key], exited(2, "", ""))));

        let missing = Getent::new(Box::new(fake.clone())).missing(&user, soon());

        assert_eq!(missing.is_some(), key.is_some(), "{user:?}");
        fake.assert_spent("the lookup");
    }
}

/// `getent` as a real child.
fn real(program: &[&str]) -> Getent {
    Getent::new(Box::new(Real::new(
        program.iter().map(|word| word.to_string()).collect(),
        environment,
    )))
}

#[skuld::test]
fn a_getent_that_is_not_there_says_nothing() {
    assert_eq!(real(&["goetia-no-such-getent"]).missing(&name("ghost"), soon()), None);
}

/// It is ended at the deadline: one left running would keep the pipe open, and a read then says `WouldBlock`.
#[skuld::test]
fn a_getent_that_does_not_end_is_ended_and_says_nothing(#[fixture(temp_dir)] dir: &Path) {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let fifo = dir.join("open-while-it-runs");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("make the fifo");
    let mut reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .expect("open the fifo to read");
    let script = format!("exec 3> '{}'; echo up >&3; exec sleep infinity", fifo.display());
    let getent = real(&["/bin/sh", "-c", &script]);

    let missing = getent.missing(&name("ghost"), Budget::Bounded(Duration::from_millis(500)).start());

    assert_eq!(missing, None);
    let mut written = String::new();
    reader.read_to_string(&mut written).expect("the end of what it wrote");
}
