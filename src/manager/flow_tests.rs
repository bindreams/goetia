use std::time::Duration;

use super::*;
use crate::decide::{self, ExternalConfig, Outcome};
use crate::error::Error;
use crate::manager::fake::fake_tests::mk;
use crate::manager::fake::{Fake, generate};
use crate::manager::{
    Budget, Excerpt, Exit, Installed, Line, LogPlace, LogTail, RunInFlight, ServiceManager, State, Step,
};
use crate::spec::{DaemonFields, DaemonSpec, Id, ServiceFields, ServiceSpec, User};
use crate::testing::service_fields;

// Fixtures ============================================================================================================

fn mk_as(id: &str, user: &str) -> DaemonSpec {
    ServiceSpec::new({
        let base = service_fields(mk(id));
        ServiceFields {
            common: DaemonFields {
                user: User::Name(user.to_string()),
                ..base.common
            },
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap()
}

/// What `Fake::render` fails with for a seeded unresolvable account.
fn unresolvable(user: &str) -> String {
    format!("account lookup failed: account `{user}` cannot be resolved (seeded)")
}

// install =============================================================================================================

/// What an install of `spec` judges is read for that install, not as a verb reads it: a backend that
/// holds an id in two stores reads each as the install needs.
#[skuld::test]
fn install_and_preview_read_what_is_at_the_id_as_an_install_of_the_spec_judges_it() {
    let fake = Fake::new();

    fake.preview_install(&mk("frpc")).unwrap();
    fake.install(&mk("frpc"), false).unwrap();

    // The install reads again only if its write raced: it did not.
    assert_eq!(fake.install_reads(), ["frpc", "frpc"]);
}

#[skuld::test]
fn install_retries_a_raced_write_until_it_lands() {
    let fake = Fake::new();
    fake.seed_write_races("frpc", 2);

    let outcome = fake.install(&mk("frpc"), false).unwrap();

    assert_eq!(outcome, Outcome::Create);
    assert_eq!(fake.writes(), 3, "two raced writes, then the one that landed");
    fake.status(&Id::try_from("frpc").unwrap())
        .expect("the artifact must be present");
    assert_eq!(
        fake.prepared(),
        [(vec![Step::Install], Budget::Unbounded)],
        "one reservation is made for every retry"
    );
}

#[skuld::test]
fn install_refuses_an_unresolvable_account_with_uninstall_advice() {
    let fake = Fake::new();
    fake.install(&mk_as("frpc", "gone"), false).unwrap();
    fake.seed_unresolvable_account("gone");

    let outcome = fake.install(&mk_as("frpc", "other"), false).unwrap();

    assert_eq!(
        outcome,
        Outcome::RefuseUnusable {
            reason: Reason::said(format!("cannot regenerate the embedded spec: {}", unresolvable("gone"))),
            recovery: Some(decide::unusable_recovery("frpc")),
        }
    );
}

#[skuld::test]
fn install_and_preview_refuse_what_only_render_for_install_refuses() {
    use crate::backend::Backend;

    let fake = Fake::new();
    fake.seed_unfit_for_install("host");
    let spec = mk_as("frpc", "host");
    fake.render(&spec).expect("`render` does not judge the host");

    for result in [
        fake.install(&spec, false).map(|_| ()),
        fake.preview_install(&spec).map(|_| ()),
    ] {
        let err = result.expect_err("the host cannot carry the definition");
        assert!(err.to_string().contains("unfit for install (seeded)"), "{err}");
    }
    assert_eq!(fake.writes(), 0);
}

/// The definition is rendered, once, before anything the backend holds or writes: a refusal of the
/// render is the one an install reports, ahead of `begin_install`'s (here an opaque id, which
/// `begin_install` refuses), so a backend's scope (SCM's lock and provider write) is never taken for
/// an install that cannot be rendered.
#[skuld::test]
fn install_renders_before_it_begins() {
    let fake = Fake::new();
    fake.seed_unfit_for_install("host");
    fake.seed_opaque("frpc");

    let err = fake
        .install(&mk_as("frpc", "host"), false)
        .expect_err("the render is refused");

    assert!(err.to_string().contains("unfit for install (seeded)"), "{err}");
    assert_eq!(fake.writes(), 0);
}

#[skuld::test]
fn install_refuses_an_undecodable_blob_with_uninstall_advice() {
    let fake = Fake::new();
    fake.seed_unusable("frpc");

    let outcome = fake.install(&mk("frpc"), false).unwrap();

    match outcome {
        Outcome::RefuseUnusable { recovery, .. } => {
            assert_eq!(recovery, Some(decide::unusable_recovery("frpc")));
        }
        other => panic!("expected RefuseUnusable, got {other:?}"),
    }
}

#[skuld::test]
fn install_refuses_a_failed_comparison_with_its_error_alone() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_installed_fails("frpc", || {
        Error::os(
            "read back the unit",
            std::io::Error::other("the unit could not be read back"),
        )
    });

    let outcome = fake.install(&mk("frpc"), false).unwrap();

    match outcome {
        Outcome::RefuseUnusable { reason, recovery } => {
            let reason = reason.to_string();
            assert!(reason.contains("the unit could not be read back"), "{reason}");
            assert_eq!(recovery, None);
        }
        other => panic!("expected RefuseUnusable, got {other:?}"),
    }
}

/// A backend that asks before its scope whether the install writes (SCM, to ask a person for a password) is told
/// yes for the outcomes that write the definition alone: a conflict or a refusal would throw the password away.
#[skuld::test]
fn an_install_read_ahead_says_whether_it_writes() {
    let (mine, theirs) = (mk("frpc"), mk_as("frpc", "svc"));
    type Seed<'a> = &'a dyn Fn(&Fake);
    let edited: Seed = &|fake| fake.install_then_hand_edit(&mk("frpc"), "# hand-added directive\n");
    let cases: [(&str, Seed, bool, bool); 9] = [
        ("Create", &|_| (), false, true),
        ("Update", &|fake| fake.seed_installed_as("frpc", &theirs), false, true),
        ("Stale", &|fake| fake.seed_stale(&mine, "0.0.1"), false, true),
        ("UpToDate", &|fake| fake.seed_installed_as("frpc", &mine), false, false),
        ("Conflict", edited, false, false),
        ("a forced Update", edited, true, true),
        (
            "RefuseForeign",
            &|fake| fake.seed_foreign("frpc", "unrelated\n"),
            false,
            false,
        ),
        (
            "RefuseOtherDaemon",
            &|fake| fake.seed_installed_as("frpc", &mk("FRPC")),
            false,
            false,
        ),
        ("RefuseUnusable", &|fake| fake.seed_unusable("frpc"), false, false),
    ];
    for (outcome, seed, force, writes) in cases {
        let fake = Fake::new();
        seed(&fake);
        fake.seed_reads_ahead();

        let installed = fake.install(&mine, force).unwrap();

        let named = outcome.strip_prefix("a forced ").unwrap_or(outcome);
        assert!(format!("{installed:?}").starts_with(named), "{outcome}: {installed:?}");
        assert_eq!(fake.read_ahead(), [writes], "{outcome}");
    }
}

/// What the read of the installed definition warns of is said once by an install that read ahead of its scope too:
/// by the read that decides.
#[skuld::test]
fn an_install_that_read_ahead_warns_once() {
    const WARNING: &str = "warning: the account could not be checked";
    let fake = Fake::new();
    fake.seed_installed_as("frpc", &mk_as("frpc", "svc"));
    fake.seed_installed_warning("frpc", WARNING);
    fake.seed_reads_ahead();
    let mut err = Vec::new();

    let outcome = install_with(&fake, &mk("frpc"), false, &mut (), &mut err).unwrap();

    assert!(matches!(outcome, Outcome::Update { .. }), "{outcome:?}");
    assert_eq!(fake.read_ahead(), [true], "it read ahead");
    assert_eq!(String::from_utf8(err).unwrap(), format!("{WARNING}\n"));
}

/// An install that fails after it read ahead never makes the read that decides, so what the read ahead warned of is
/// said with the failure, which it may explain.
#[skuld::test]
fn an_install_that_fails_after_it_read_ahead_says_what_that_read_warned_of() {
    const WARNING: &str = "warning: the account could not be checked";
    let fake = Fake::new();
    fake.seed_installed_as("frpc", &mk_as("frpc", "svc"));
    fake.seed_installed_warning("frpc", WARNING);
    fake.seed_reads_ahead();
    fake.seed_no_manager();
    let mut err = Vec::new();

    let failed = install_with(&fake, &mk("frpc"), false, &mut (), &mut err).unwrap_err();

    assert!(matches!(failed, Error::NoManager { .. }), "{failed:?}");
    assert_eq!(fake.read_ahead(), [true], "it read ahead");
    assert_eq!(String::from_utf8(err).unwrap(), format!("{WARNING}\n"));
}

/// An install whose read under the scope fails says what the read ahead of it warned of; one whose later read fails, after
/// a write that raced, has said it by then. Either way once.
#[skuld::test]
fn an_install_whose_read_fails_says_once_what_an_earlier_read_warned_of() {
    const WARNING: &str = "warning: the account could not be checked";
    // The first read is the one ahead of the scope.
    for (races, failing_read) in [(0, 2), (1, 3)] {
        let fake = Fake::new();
        fake.seed_installed_as("frpc", &mk_as("frpc", "svc"));
        fake.seed_installed_warning("frpc", WARNING);
        fake.seed_reads_ahead();
        fake.seed_write_races("frpc", races);
        fake.seed_install_read_fails("frpc", failing_read);
        let mut err = Vec::new();

        let failed = install_with(&fake, &mk("frpc"), false, &mut (), &mut err).unwrap_err();

        assert!(
            matches!(failed, Error::Undetermined { .. }),
            "read {failing_read}: {failed:?}"
        );
        assert_eq!(fake.read_ahead(), [true], "read {failing_read}: it read ahead");
        assert_eq!(
            String::from_utf8(err).unwrap(),
            format!("{WARNING}\n"),
            "read {failing_read}"
        );
    }
}

/// A preview says what its read of the installed definition warned of, once.
#[skuld::test]
fn a_preview_warns_once() {
    const WARNING: &str = "warning: the account could not be checked";
    let fake = Fake::new();
    fake.seed_installed_as("frpc", &mk_as("frpc", "svc"));
    fake.seed_installed_warning("frpc", WARNING);
    let mut err = Vec::new();

    let outcome = preview_with(&fake, &mk("frpc"), &mut err).unwrap();

    assert!(matches!(outcome, Outcome::Update { .. }), "{outcome:?}");
    assert_eq!(String::from_utf8(err).unwrap(), format!("{WARNING}\n"));
}

/// The write must notice the id changed since it was read. A flow that retried the write with the
/// stale read would overwrite what appeared.
#[skuld::test]
fn a_write_that_loses_to_a_foreign_entry_refuses_and_overwrites_nothing() {
    let fake = Fake::new();
    fake.seed_write_interloper("frpc", "some pre-existing, unrelated service\n");

    let outcome = fake.install(&mk("frpc"), false).unwrap();

    assert!(matches!(outcome, Outcome::RefuseForeign { .. }), "{outcome:?}");
    assert_eq!(fake.writes(), 1, "the raced write is not retried over a foreign entry");
    let after = fake.preview_install(&mk("frpc")).unwrap();
    assert!(matches!(after, Outcome::RefuseForeign { .. }), "{after:?}");
}

/// A manager that matches ids case-insensitively answers a request for `FRPC` with `frpc`'s
/// service. The snapshot is named `FRPC`; its blob says `frpc`. No flag lets a write replace it.
#[skuld::test]
fn install_and_preview_refuse_a_service_the_manager_finds_for_another_daemon() {
    let fake = Fake::new();
    fake.seed_installed_as("FRPC", &mk("frpc"));
    let requested = mk("FRPC");
    let expected = Outcome::RefuseOtherDaemon {
        installed: Id::try_from("frpc").unwrap(),
    };

    for force in [false, true] {
        assert_eq!(fake.install(&requested, force).unwrap(), expected, "force={force}");
    }
    assert_eq!(fake.preview_install(&requested).unwrap(), expected);
    assert_eq!(fake.writes(), 0, "the installed service must not be written over");
}

/// An install that ends `UpToDate` after a write that raced ends where the desired definition is known
/// to stand, so what the write made is settled on that exit too (and kept, not taken back when the scope
/// drops): a scope left unsettled there is removed by its drop under a definition that stands.
#[skuld::test]
fn an_install_that_ends_up_to_date_settles_what_an_earlier_write_made() {
    let theirs = mk("frpc");
    let fake = Fake::new();
    fake.seed_write_interloper("frpc", generate(&theirs));

    assert_eq!(fake.install(&theirs, false).unwrap(), Outcome::UpToDate);

    assert_eq!(fake.writes(), 1);
    assert_eq!(fake.settles(), 2, "after the raced write, and on the exit that stands");
}

/// The scope settles after every write, the raced ones included, and asks whether the definition stands
/// only if the write made something (see `Settle`) and did not land: a write that landed knows it
/// does, and one that made nothing has nothing to keep or take back.
#[skuld::test]
fn an_install_settles_after_every_write_and_asks_for_the_standing_only_of_a_write_that_made_something_and_did_not_land()
{
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    assert_eq!(fake.settles(), 1);
    assert_eq!(fake.standings(), 0);

    let fake = Fake::new();
    fake.seed_write_races("frpc", 2);
    fake.install(&mk("frpc"), false).unwrap();
    assert_eq!(fake.settles(), 3);
    assert_eq!(
        fake.standings(),
        0,
        "writes that made nothing have nothing to keep or take back"
    );

    let fake = Fake::new();
    fake.seed_write_makes_something("frpc");
    fake.install(&mk("frpc"), false).unwrap();
    assert_eq!(fake.settles(), 1);
    assert_eq!(fake.standings(), 0, "a write that landed is not read back");

    let fake = Fake::new();
    fake.seed_write_makes_something("frpc");
    fake.seed_write_races("frpc", 1);
    fake.install(&mk("frpc"), false).unwrap();
    assert_eq!(fake.settles(), 2);
    assert_eq!(
        fake.standings(),
        1,
        "only the raced write that made something is read back"
    );
}

/// An install that finds the definition up to date still sees to what stands beside it; one that writes
/// does that in its write.
#[skuld::test]
fn an_install_sees_to_what_stands_beside_the_definition_only_when_it_is_up_to_date() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    assert_eq!(fake.ensures(), 0, "a write makes it itself");

    assert_eq!(fake.install(&mk("frpc"), false).unwrap(), Outcome::UpToDate);

    assert_eq!(fake.ensures(), 1);
}

/// What the up-to-date install makes beside the definition is kept.
#[skuld::test]
fn what_an_up_to_date_install_makes_beside_the_definition_is_kept() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_write_makes_something("frpc");

    assert_eq!(fake.install(&mk("frpc"), false).unwrap(), Outcome::UpToDate);

    assert_eq!(fake.taken_back(), 0);
    assert_eq!(
        fake.standings(),
        0,
        "the definition stands: nothing is read back to ask"
    );
}

/// What a step of the hook finished making before a later step failed (the directories, then the reload)
/// is kept, and the hook's error is the install's.
#[skuld::test]
fn a_failed_hook_keeps_what_it_made_and_its_error_is_the_installs() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_write_makes_something("frpc");
    fake.seed_ensure_fails("frpc", || Error::DirectoryRefused {
        path: "/var/log/frpc".into(),
        why: "seeded".to_string(),
    });
    let settled_before = fake.settles();

    let err = fake.install(&mk("frpc"), false).expect_err("the hook fails");

    assert!(matches!(err, Error::DirectoryRefused { .. }), "{err:?}");
    assert_eq!(fake.ensures(), 1);
    assert_eq!(fake.taken_back(), 0, "the directory it made is kept");
    assert_eq!(
        fake.settles() - settled_before,
        1,
        "the second install settled once, on the failing path"
    );
}

/// What the interloper wrote is read afresh and decided on, whichever of `decide`'s rows it hits.
#[skuld::test]
fn a_write_that_loses_to_an_ours_entry_follows_that_entry() {
    let theirs = mk("frpc");
    let mine = mk_as("frpc", "svc");
    let hand_edited = format!("{}# hand-added directive\n", generate(&theirs));

    // Same spec: nothing is left to write.
    let fake = Fake::new();
    fake.seed_write_interloper("frpc", generate(&theirs));
    assert_eq!(fake.install(&theirs, false).unwrap(), Outcome::UpToDate);
    assert_eq!(fake.writes(), 1);

    // A clean entry of another spec: updated, and the update lands.
    let fake = Fake::new();
    fake.seed_write_interloper("frpc", generate(&theirs));
    let outcome = fake.install(&mine, false).unwrap();
    assert!(matches!(outcome, Outcome::Update { .. }), "{outcome:?}");
    assert_eq!(fake.writes(), 2, "the raced write, then the one over the new state");
    assert_eq!(fake.preview_install(&mine).unwrap(), Outcome::UpToDate);

    // A hand-edited entry: refused as a conflict, and the edit survives.
    let fake = Fake::new();
    fake.seed_write_interloper("frpc", hand_edited);
    let outcome = fake.install(&mine, false).unwrap();
    assert!(matches!(outcome, Outcome::Conflict { .. }), "{outcome:?}");
    assert_eq!(fake.writes(), 1);
    let after = fake.preview_install(&mine).unwrap();
    assert!(matches!(after, Outcome::Conflict { .. }), "{after:?}");
}

/// The recovery for configuration a write will not remove reaches the user from `install` and
/// `preview_install`; only `--force` over what a write does remove goes through.
#[skuld::test]
fn external_configuration_is_carried_into_the_outcome() {
    let recovery = "remove /etc/drop-in by hand".to_string();

    let hand_edited = Fake::new();
    hand_edited.install_then_hand_edit(&mk("frpc"), "# hand-added directive\n");
    hand_edited.seed_external(
        "frpc",
        ExternalConfig::Unclearable {
            recovery: recovery.clone(),
        },
    );
    for outcome in [
        hand_edited.install(&mk_as("frpc", "svc"), false).unwrap(),
        hand_edited.preview_install(&mk_as("frpc", "svc")).unwrap(),
    ] {
        match outcome {
            Outcome::Conflict {
                unclearable_recovery, ..
            } => assert_eq!(unclearable_recovery, Some(recovery.clone())),
            other => panic!("expected Conflict, got {other:?}"),
        }
    }

    // A stale entry that carries external configuration is a conflict unless forced.
    let stale = Fake::new();
    stale.seed_stale(&mk("frpc"), "0.0.1");
    stale.seed_external("frpc", ExternalConfig::Clearable);
    for outcome in [
        stale.install(&mk("frpc"), false).unwrap(),
        stale.preview_install(&mk("frpc")).unwrap(),
    ] {
        match outcome {
            Outcome::Conflict {
                unclearable_recovery, ..
            } => assert_eq!(unclearable_recovery, None),
            other => panic!("expected Conflict, got {other:?}"),
        }
    }
    let forced = stale.install(&mk("frpc"), true).unwrap();
    assert!(matches!(forced, Outcome::Stale { .. }), "{forced:?}");
}

// regenerate ==========================================================================================================

/// A service whose host the provider now names elsewhere is the spec's own, unchanged: judged by
/// the installed host, it is an `Update` to the new one, never a hand-edit's `Conflict`.
#[skuld::test]
fn moved_shim_reads_as_update() {
    let fake = Fake::new();
    fake.seed_host("old");
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_host("new");

    let previewed = fake.preview_install(&mk("frpc")).unwrap();
    let installed = fake.install(&mk("frpc"), false).unwrap();

    assert!(matches!(previewed, Outcome::Update { .. }), "{previewed:?}");
    assert!(matches!(installed, Outcome::Update { .. }), "{installed:?}");
}

/// `status` and `list` only check that the stored spec still regenerates, which needs no provider.
#[skuld::test]
fn status_and_list_use_regenerate() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_no_provider();

    fake.status(&Id::try_from("frpc").unwrap())
        .expect("status regenerates, which needs no provider");
    let listed = fake.list().unwrap();

    assert!(
        matches!(listed.as_slice(), [Installed::Ours { spec, .. }] if spec.common().id.as_str() == "frpc"),
        "{listed:?}"
    );
}

/// A name that is no id has no snapshot, so it is reported by that name alone, whatever its spec
/// would do when regenerated.
#[skuld::test]
fn misnamed_entry_is_reported_without_regenerating() {
    let fake = Fake::new();
    let name = "not a valid id";
    fake.seed_foreign(name, generate(&mk_as("frpc", "gone")));
    fake.seed_unresolvable_account("gone");
    let invalid = Id::try_from(name).unwrap_err();

    let listed = fake.list().unwrap();

    let [entry @ Installed::OursUnusable { name: got, .. }] = listed.as_slice() else {
        panic!("one unusable entry expected, got {listed:?}");
    };
    assert_eq!(got, name);
    assert_eq!(
        entry.unusable_reason(),
        Some(format!("marked ours, but its name is not a valid daemon id: {invalid}"))
    );
}

// status and list =====================================================================================================

#[skuld::test]
fn status_reports_an_unresolvable_account_as_an_error() {
    let fake = Fake::new();
    fake.install(&mk_as("frpc", "gone"), false).unwrap();
    fake.seed_unresolvable_account("gone");

    let err = fake.status(&Id::try_from("frpc").unwrap()).unwrap_err();

    match &err {
        Error::Step { .. } => assert_eq!(
            err.report().to_string(),
            format!("`frpc`'s embedded spec cannot be regenerated: {}", unresolvable("gone"))
        ),
        other => panic!("expected Error::Step, got {other:?}"),
    }
}

fn installed_host_unreadable() -> Error {
    Error::InstalledUnreadable {
        id: "frpc".to_string(),
        source: Box::new(Error::os(
            "query configuration for `frpc`",
            std::io::Error::other("access denied"),
        )),
    }
}

/// The one place a failed `regenerate` is told apart: `judge`, `status` and `list` all use it.
#[skuld::test]
fn a_failed_read_of_the_installed_host_is_told_from_a_spec_that_cannot_be_regenerated() {
    assert!(matches!(
        RegenerationFailure::of(installed_host_unreadable()),
        RegenerationFailure::HostUnreadable(Error::InstalledUnreadable { .. })
    ));
    assert!(matches!(
        RegenerationFailure::of(Error::os("resolve the account", std::io::Error::other("gone"))),
        RegenerationFailure::SpecUnregenerable(Error::Os { .. })
    ));
}

/// The read's failure is found under the wrappers a backend puts around it, as the classification of
/// `NotInstalled` does: the whole error is kept, wrappers included.
#[skuld::test]
fn a_failed_read_of_the_installed_host_is_found_under_a_step_or_a_kept_error() {
    let stepped = Error::Step {
        what: "regenerate".to_string(),
        source: Box::new(installed_host_unreadable()),
    };
    let kept = Error::Kept(Arc::new(installed_host_unreadable()));

    for wrapped in [stepped, kept] {
        match RegenerationFailure::of(wrapped) {
            RegenerationFailure::HostUnreadable(whole) => {
                assert!(
                    whole.report().to_string().contains("failed to query configuration"),
                    "{whole:?}"
                )
            }
            RegenerationFailure::SpecUnregenerable(e) => panic!("classified as a spec failure: {e:?}"),
        }
    }
    assert!(matches!(
        RegenerationFailure::of(Error::Step {
            what: "regenerate".to_string(),
            source: Box::new(Error::os("resolve the account", std::io::Error::other("gone"))),
        }),
        RegenerationFailure::SpecUnregenerable(_)
    ));
}

/// A failed read of what is installed is not a spec that cannot be regenerated.
#[skuld::test]
fn status_names_a_failed_read_of_the_installed_host_as_that() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_installed_fails("frpc", installed_host_unreadable);

    let err = fake.status(&Id::try_from("frpc").unwrap()).unwrap_err();

    assert_eq!(
        err.report().to_string(),
        "read `frpc`'s installed host: failed to query configuration for `frpc`: access denied"
    );
    assert!(matches!(err, Error::InstalledUnreadable { .. }), "{err:?}");
}

#[skuld::test]
fn list_names_a_failed_read_of_the_installed_host_as_that() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_installed_fails("frpc", installed_host_unreadable);

    let listed = fake.list().unwrap();

    let [entry @ Installed::OursUnusable { name, .. }] = listed.as_slice() else {
        panic!("one unusable entry expected, got {listed:?}");
    };
    assert_eq!(name, "frpc");
    assert_eq!(
        entry.unusable_reason().as_deref(),
        Some("read `frpc`'s installed host: failed to query configuration for `frpc`: access denied")
    );
}

/// The read finding the service gone is absence, however it is labelled.
#[skuld::test]
fn list_omits_a_service_whose_installed_host_read_found_it_gone() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_installed_fails("frpc", || Error::InstalledUnreadable {
        id: "frpc".to_string(),
        source: Box::new(Error::NotInstalled { id: "frpc".to_string() }),
    });

    assert!(fake.list().unwrap().is_empty());
}

#[skuld::test]
fn list_reports_an_unresolvable_account_as_ours_unusable() {
    let fake = Fake::new();
    fake.install(&mk_as("frpc", "gone"), false).unwrap();
    fake.seed_unresolvable_account("gone");

    let listed = fake.list().unwrap();

    let [entry @ Installed::OursUnusable { name, reason }] = listed.as_slice() else {
        panic!("one unusable entry expected, got {listed:?}");
    };
    assert_eq!(name, "frpc");
    assert!(
        matches!(reason.cause(), Some(Error::AccountLookup { .. })),
        "{reason:?}"
    );
    assert_eq!(
        entry.unusable_reason().as_deref(),
        Some(
            format!(
                "marked ours, but its embedded spec cannot be regenerated: {}",
                unresolvable("gone")
            )
            .as_str()
        )
    );
}

#[skuld::test]
fn list_reports_a_failed_live_status_as_ours_unusable() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.install(&mk("other"), false).unwrap();
    fake.seed_live_status_fails("frpc", || {
        Error::os("query the live state", std::io::Error::other("state unavailable"))
    });

    let listed = fake.list().unwrap();

    assert_eq!(
        listed.len(),
        2,
        "one entry's failure must not take down the others: {listed:?}"
    );
    assert!(
        listed
            .iter()
            .any(|e| matches!(e, Installed::OursUnusable { name, reason }
                if name == "frpc" && matches!(reason.cause(), Some(Error::Os { .. })))
                && e.unusable_reason().as_deref()
                    == Some(
                        "marked ours, but its live state could not be queried: failed to query the live state: state \
                     unavailable"
                    )),
        "{listed:?}"
    );
    assert!(
        listed
            .iter()
            .any(|e| matches!(e, Installed::Ours { spec, .. } if spec.common().id.as_str() == "other")),
        "{listed:?}"
    );
    match fake.status(&Id::try_from("frpc").unwrap()) {
        Err(e @ Error::Os { .. }) => assert_eq!(
            e.report().to_string(),
            "failed to query the live state: state unavailable"
        ),
        other => panic!("status of the same id must return the error, got {other:?}"),
    }
}

#[skuld::test]
fn list_reports_a_name_that_is_not_an_id_without_querying_it() {
    let fake = Fake::new();
    let name = "not a valid id";
    fake.seed_foreign(name, generate(&mk("frpc")));
    fake.install(&mk("other"), false).unwrap();
    let invalid = Id::try_from(name).unwrap_err();

    let listed = fake.list().unwrap();

    assert_eq!(listed.len(), 2, "{listed:?}");
    assert!(
        listed
            .iter()
            .any(|e| matches!(e, Installed::OursUnusable { name: got, reason }
                if got == name && matches!(reason.cause(), Some(Error::Invalid { .. })))
                && e.unusable_reason()
                    == Some(format!("marked ours, but its name is not a valid daemon id: {invalid}"))),
        "{listed:?}"
    );
    assert!(
        listed
            .iter()
            .any(|e| matches!(e, Installed::Ours { spec, .. } if spec.common().id.as_str() == "other")),
        "{listed:?}"
    );
}

/// The reasons a marked entry is unusable come in a fixed order: its blob first, its name last.
#[skuld::test]
fn list_reports_an_undecodable_blob_before_a_name_that_is_not_an_id() {
    let fake = Fake::new();
    let name = "not a valid id";
    fake.seed_unusable(name);

    let listed = fake.list().unwrap();

    match listed.as_slice() {
        [entry @ Installed::OursUnusable { name: got, .. }] => {
            assert_eq!(got, name);
            let reason = entry.unusable_reason().expect("an unusable entry has a reason");
            assert!(
                reason.starts_with("blob: "),
                "the blob's reason, not the name's: {reason}"
            );
        }
        other => panic!("one unusable entry expected, got {other:?}"),
    }
}

#[skuld::test]
fn list_omits_an_entry_that_vanished_before_its_live_query() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.install(&mk("other"), false).unwrap();
    fake.seed_live_status_gone("frpc");

    let listed = fake.list().unwrap();

    assert_eq!(listed.len(), 1, "{listed:?}");
    assert!(
        matches!(&listed[0], Installed::Ours { spec, .. } if spec.common().id.as_str() == "other"),
        "{listed:?}"
    );
}

#[skuld::test]
fn list_aborts_on_no_manager() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_no_manager();

    let result = fake.list();

    assert!(matches!(result, Err(Error::NoManager { .. })), "{result:?}");
}

#[skuld::test]
fn status_and_gate_carry_a_backend_foreign_recovery() {
    let fake = Fake::new();
    fake.seed_residual_artifact("leftover");
    fake.seed_residual_recovery("advised", "remove the leftover by hand");

    for (id, recovery) in [
        ("leftover", decide::foreign_recovery("leftover")),
        ("advised", "remove the leftover by hand".to_string()),
    ] {
        let id = Id::try_from(id).unwrap();
        for (what, result) in [
            ("status", fake.status(&id).map(drop)),
            ("owned", owned(&fake, &id).map(drop)),
        ] {
            match result {
                Err(Error::Foreign { recovery: got, .. }) => assert_eq!(got, recovery, "{what} of {id}"),
                other => panic!("{what} of {id} must be Foreign, got {other:?}"),
            }
        }
    }
}

// owned ===============================================================================================================

#[skuld::test]
fn owned_maps_absent_foreign_and_marked() {
    let fake = Fake::new();
    fake.seed_foreign("stranger", "not a goetia artifact\n");
    fake.install(&mk("ours"), false).unwrap();
    fake.seed_unusable("corrupt");
    let id = |s: &str| Id::try_from(s).unwrap();

    assert!(matches!(owned(&fake, &id("nobody")), Err(Error::NotInstalled { .. })));
    assert!(matches!(owned(&fake, &id("stranger")), Err(Error::Foreign { .. })));
    assert!(owned(&fake, &id("ours")).is_ok());
    assert!(
        owned(&fake, &id("corrupt")).is_ok(),
        "the marker alone is proof of ownership"
    );
}

/// A verb takes the snapshot the gate yields, so the blanket impl alone gates every verb: on an id
/// that is not goetia's each says why, and the backend is never asked to act. The one thing it is
/// asked is the cleanup `uninstall` of an absent id offers it, which acts on nothing of the id's.
#[skuld::test]
fn every_verb_on_an_id_that_is_not_ours_reports_why_and_performs_nothing() {
    let fake = Fake::new();
    fake.seed_native_restart();
    fake.seed_foreign("stranger", "not a goetia artifact\n");
    let absent = Id::try_from("nobody").unwrap();
    let foreign = Id::try_from("stranger").unwrap();
    let budget = crate::manager::Budget::DEFAULT;
    let mgr: &dyn ServiceManager = &fake;
    type Verb<'a> = (&'a str, &'a dyn Fn(&Id) -> Result<()>);
    let verbs: [Verb; 9] = [
        ("uninstall", &|id| mgr.uninstall(id, RunInFlight::Stop)),
        ("enable", &|id| mgr.enable(id)),
        ("disable", &|id| mgr.disable(id)),
        ("start", &|id| mgr.start(id, budget).map(drop)),
        ("stop", &|id| mgr.stop(id, Some(budget))),
        ("kill", &|id| mgr.kill(id)),
        ("request_restart", &|id| {
            mgr.request_restart(id).expect("this fake restarts natively")
        }),
        ("request_start_after_stop", &|id| mgr.request_start_after_stop(id)),
        ("status", &|id| mgr.status(id).map(drop)),
    ];

    for (verb, run) in verbs {
        let result = run(&absent);
        assert!(
            matches!(&result, Err(Error::NotInstalled { id }) if id == "nobody"),
            "{verb} of an absent id: {result:?}"
        );
        let result = run(&foreign);
        assert!(
            matches!(&result, Err(Error::Foreign { id, .. }) if id == "stranger"),
            "{verb} of a foreign id: {result:?}"
        );
    }

    assert_eq!(
        fake.calls(),
        [("uninstall_absent", "nobody".to_string())],
        "no verb reached the backend but the absent id's cleanup, once"
    );
    assert!(
        fake.prepared().iter().all(|(steps, _)| steps.is_empty()),
        "no verb reserved a step before the gate passed: {:?}",
        fake.prepared()
    );
    assert_eq!(fake.writes(), 0);
    let after = fake.preview_install(&mk("stranger")).unwrap();
    assert!(matches!(after, Outcome::RefuseForeign { .. }), "{after:?}");
}

// scan ================================================================================================================

type Names = std::vec::IntoIter<std::io::Result<String>>;

fn named(items: Vec<std::io::Result<String>>) -> std::io::Result<Names> {
    Ok(items.into_iter())
}

fn op_and_cause(op: &'static str, e: std::io::Error) -> Error {
    Error::os(op, e)
}

/// Collecting into a `Result` instead would discard every name enumerated before a later one
/// faulted, which reports each of them absent.
#[skuld::test]
fn scan_keeps_entries_before_a_mid_pass_fault() {
    let items = vec![
        Ok("named-before-the-fault".to_string()),
        Err(std::io::Error::other("injected mid-scan failure")),
        Ok("never-reached".to_string()),
    ];
    let mut kept = Vec::new();

    let reported = scan(
        "the place",
        named(items),
        |names| Box::new(names),
        op_and_cause,
        |name| kept.push(name),
    );

    assert_eq!(kept, ["named-before-the-fault"], "the pass stops at the fault");
    match reported {
        Some(Installed::Undetermined { name: None, reason }) => {
            let reason = reason.to_string();
            assert!(reason.contains("the place"), "{reason}");
            assert!(
                reason.contains("failed to enumerate: injected mid-scan failure"),
                "{reason}"
            );
        }
        other => panic!("a pass that stopped early must say what it did not reach, got {other:?}"),
    }
}

/// Absence is established: an empty scan with nothing outstanding, not an unfinished one.
#[skuld::test]
fn scan_treats_a_missing_location_as_empty() {
    let mut kept = Vec::new();

    let reported = scan::<Names, String>(
        "the place",
        Err(std::io::ErrorKind::NotFound.into()),
        |names| Box::new(names),
        op_and_cause,
        |name| kept.push(name),
    );

    assert!(kept.is_empty(), "{kept:?}");
    assert!(reported.is_none(), "{reported:?}");
}

/// The outcome that must never be confused with the one above: a location that is there and will
/// not open leaves the pass unfinished, so no id may be concluded absent.
#[skuld::test]
fn scan_reports_a_location_that_will_not_open() {
    let mut kept = Vec::new();

    let reported = scan::<Names, String>(
        "the place",
        Err(std::io::ErrorKind::PermissionDenied.into()),
        |names| Box::new(names),
        op_and_cause,
        |name| kept.push(name),
    );

    assert!(kept.is_empty(), "{kept:?}");
    match reported {
        Some(Installed::Undetermined { name: None, reason }) => {
            let reason = reason.to_string();
            assert!(reason.contains("the place"), "{reason}");
            assert!(reason.contains("failed to open:"), "{reason}");
        }
        other => panic!("a location that exists and will not open establishes no absence, got {other:?}"),
    }
}

#[skuld::test]
fn scan_that_finishes_reports_nothing() {
    let mut kept = Vec::new();

    let reported = scan(
        "the place",
        named(vec![Ok("a".to_string()), Ok("b".to_string())]),
        |names| Box::new(names),
        op_and_cause,
        |name| kept.push(name),
    );

    assert_eq!(kept, ["a", "b"]);
    assert!(reported.is_none(), "{reported:?}");
}

/// The text of a directory pass that stopped, which every directory-scanning backend hands
/// `scan` as its `detail`. Injected here because no real `readdir` fails on request.
#[cfg(unix)]
#[skuld::test]
fn a_directory_pass_that_stopped_is_worded_by_where_it_stopped() {
    let e = std::io::Error::other("injected mid-scan failure");

    let again = || std::io::Error::other("injected mid-scan failure");

    assert_eq!(
        directory_detail("enumerate", e).report().to_string(),
        "failed to read a directory entry: injected mid-scan failure"
    );
    assert_eq!(
        directory_detail("open", again()).report().to_string(),
        "failed to read directory: injected mid-scan failure"
    );
}

// single verbs reserve ================================================================================================

/// The verbs that draw on a reservation, each run on `mgr` as the blanket impl runs it outside a
/// sequence, with the step it reserves for and the budget it reserves under.
#[allow(clippy::type_complexity)]
fn single_verbs<'a>(
    mgr: &'a dyn ServiceManager,
    id: &'a Id,
    spec: &'a DaemonSpec,
) -> Vec<(&'static str, Step, Budget, Box<dyn Fn() -> Result<()> + 'a>)> {
    let budget = Budget::DEFAULT;
    vec![
        (
            "install",
            Step::Install,
            Budget::Unbounded,
            Box::new(|| mgr.install(spec, true).map(drop)),
        ),
        (
            "start",
            Step::Start,
            budget,
            Box::new(move || mgr.start(id, budget).map(drop)),
        ),
        ("stop", Step::Stop, budget, Box::new(move || mgr.stop(id, Some(budget)))),
        ("kill", Step::Kill, Budget::Unbounded, Box::new(|| mgr.kill(id))),
        (
            "uninstall",
            Step::Uninstall,
            Budget::Unbounded,
            Box::new(|| mgr.uninstall(id, RunInFlight::Stop)),
        ),
        (
            "request_start_after_stop",
            Step::RequestStartAfterStop,
            Budget::Immediate,
            Box::new(|| mgr.request_start_after_stop(id)),
        ),
    ]
}

/// Each verb run outside a sequence reserves for its own step, under the budget it runs with. `kill`
/// and `uninstall` count what `stop` does on a real backend, so only the step recorded tells them
/// apart.
#[skuld::test]
fn a_single_verb_reserves_for_its_own_step() {
    let spec = mk("frpc");
    let id = spec.common().id.clone();
    let fake = Fake::new();
    let mgr: &dyn ServiceManager = &fake;
    for (verb, step, budget, run) in single_verbs(mgr, &id, &spec) {
        fake.install(&spec, true).unwrap();
        let before = fake.prepared().len();

        // Whether the verb then succeeds is not the question: its reservation comes first.
        drop(run());

        assert_eq!(fake.prepared()[before..], [(vec![step], budget)], "{verb}");
    }
}

/// A single verb whose reservation cannot be made sends nothing and fails as `Error::Reservation`
/// carrying its id, whichever verb it is.
#[skuld::test]
fn a_single_verb_that_cannot_reserve_sends_nothing_and_names_its_id() {
    let spec = mk("frpc");
    let id = spec.common().id.clone();
    let fake = Fake::new();
    fake.install(&spec, false).unwrap();
    let (calls, writes) = (fake.calls(), fake.writes());
    let mgr: &dyn ServiceManager = &fake;

    for (verb, step, _, run) in single_verbs(mgr, &id, &spec) {
        fake.seed_prepare_fails(step);

        let result = run();

        assert!(
            matches!(&result, Err(Error::Reservation { id: Some(named), .. }) if named == "frpc"),
            "{verb}: {result:?}"
        );
        assert_eq!(fake.calls(), calls, "{verb} reached the backend");
        assert_eq!(fake.writes(), writes, "{verb} wrote");
        assert!(fake.status(&id).is_ok(), "{verb} removed the service");
    }
}

// sequence ============================================================================================================

/// A prepared step is used once, and only a prepared step: a verb that was not prepared for cannot
/// have had anything reserved, so it is a miscount, loud in every debug build.
#[cfg(debug_assertions)]
#[skuld::test]
#[should_panic(
    expected = "[Start] was not prepared for, or already ran: it would draw on a reservation not counted for it"
)]
fn a_sequence_refuses_a_verb_it_was_not_prepared_for() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    let id = Id::try_from("frpc").unwrap();
    let mut sequence = fake.prepare(&[Step::Stop], Budget::DEFAULT).unwrap();

    drop(sequence.start(&id, Budget::DEFAULT));
}

#[cfg(debug_assertions)]
#[skuld::test]
#[should_panic(
    expected = "[Stop] was not prepared for, or already ran: it would draw on a reservation not counted for it"
)]
fn a_sequence_refuses_a_step_run_twice() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    let id = Id::try_from("frpc").unwrap();
    let mut sequence = fake.prepare(&[Step::Stop], Budget::DEFAULT).unwrap();

    sequence.stop(&id, Some(Budget::DEFAULT)).unwrap();
    drop(sequence.stop(&id, Some(Budget::DEFAULT)));
}

/// `restart --timeout 0` prepares `Start` and runs `request_start_after_stop`: a request for a start
/// spends the step a start does, and that one.
#[cfg(debug_assertions)]
#[skuld::test]
fn a_prepared_start_covers_a_start_requested_after_a_stop() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    let id = Id::try_from("frpc").unwrap();
    let mut sequence = fake.prepare(&[Step::Stop, Step::Start], Budget::Immediate).unwrap();

    sequence.stop(&id, Some(Budget::Immediate)).unwrap();
    let requested = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(sequence.request_start_after_stop(&id));
    }));
    assert!(requested.is_ok(), "the request drew on no prepared step");
    let again = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(sequence.start(&id, Budget::Immediate));
    }));
    assert!(again.is_err(), "the request spent the prepared start");
}

/// A request for a start spends the step made for exactly that before it falls back to `Start`,
/// so a sequence prepared for both can still start afterwards.
#[cfg(debug_assertions)]
#[skuld::test]
fn a_requested_start_spends_its_own_step_before_start() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    let id = Id::try_from("frpc").unwrap();
    let mut sequence = fake
        .prepare(&[Step::RequestStartAfterStop, Step::Start], Budget::Immediate)
        .unwrap();

    sequence.request_start_after_stop(&id).unwrap();

    sequence.start(&id, Budget::Immediate).unwrap();
}

/// The cover goes one way: a step prepared for the request alone does not count a start.
#[cfg(debug_assertions)]
#[skuld::test]
#[should_panic(
    expected = "[Start] was not prepared for, or already ran: it would draw on a reservation not counted for it"
)]
fn a_step_prepared_for_a_requested_start_does_not_cover_a_start() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    let id = Id::try_from("frpc").unwrap();
    let mut sequence = fake.prepare(&[Step::RequestStartAfterStop], Budget::Immediate).unwrap();

    drop(sequence.start(&id, Budget::DEFAULT));
}

/// A verb the ownership gate refuses draws nothing, so it spends nothing: the sequence still holds
/// every step, the refused one included, and runs it once the gate lets it through.
#[cfg(debug_assertions)]
#[skuld::test]
fn a_verb_the_gate_refuses_spends_no_step() {
    let fake = Fake::new();
    let id = Id::try_from("frpc").unwrap();
    let mut sequence = fake.prepare(&[Step::Stop, Step::Start], Budget::DEFAULT).unwrap();

    let refused = sequence.stop(&id, Some(Budget::DEFAULT));

    assert!(matches!(refused, Err(Error::NotInstalled { .. })), "{refused:?}");
    fake.install(&mk("frpc"), false).unwrap();
    sequence.stop(&id, Some(Budget::DEFAULT)).unwrap();
    sequence.start(&id, Budget::DEFAULT).unwrap();
}

/// An install run in a sequence draws on the reservation the sequence made, and makes none of its
/// own: that is how one gate pass serves the install and the steps after it.
#[skuld::test]
fn a_sequence_installs_on_its_own_reservation() {
    let fake = Fake::new();
    let spec = mk("frpc");
    let mut sequence = fake.prepare(&[Step::Install, Step::Start], Budget::DEFAULT).unwrap();

    let outcome = sequence.install(&spec, false).unwrap();
    sequence.enable(&spec.common().id).unwrap();
    sequence.start(&spec.common().id, Budget::DEFAULT).unwrap();

    assert_eq!(outcome, Outcome::Create);
    assert_eq!(
        fake.prepared(),
        [(vec![Step::Install, Step::Start], Budget::DEFAULT)],
        "the sequence's reservation is the only one"
    );
}

#[cfg(debug_assertions)]
#[skuld::test]
#[should_panic(
    expected = "[Install] was not prepared for, or already ran: it would draw on a reservation not counted for it"
)]
fn a_sequence_refuses_an_install_it_was_not_prepared_for() {
    let fake = Fake::new();
    let mut sequence = fake.prepare(&[Step::Start], Budget::DEFAULT).unwrap();

    drop(sequence.install(&mk("frpc"), false));
}

/// `enable` draws nothing, so it spends no step: the sequence still holds each one it was prepared
/// for, and `enable` runs with none prepared.
#[cfg(debug_assertions)]
#[skuld::test]
fn an_enable_in_a_sequence_spends_no_step() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    let id = Id::try_from("frpc").unwrap();
    let mut sequence = fake.prepare(&[Step::Start], Budget::DEFAULT).unwrap();

    sequence.enable(&id).unwrap();
    // The one step is still there for the start: spending it again is what panics.
    let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(sequence.start(&id, Budget::DEFAULT))
    }));
    assert!(first.is_ok(), "enable spent the step the start was prepared for");
    let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(sequence.start(&id, Budget::DEFAULT))
    }));
    assert!(second.is_err(), "the start spent it");

    let mut none = fake.prepare(&[], Budget::DEFAULT).unwrap();
    none.enable(&id).unwrap();
}

// run =================================================================================================================

fn a_task(id: &str) -> DaemonSpec {
    crate::testing::task(id, vec![crate::spec::test_support::program("job")], Some("0 3 * * *"))
}

fn an_unscheduled_task(id: &str) -> DaemonSpec {
    crate::testing::task(id, vec![crate::spec::test_support::program("job")], None)
}

fn run_of(fake: &Fake, id: &str) -> (Result<crate::manager::Exit>, String) {
    let mut out = Vec::new();
    let result = fake.run(&Id::try_from(id).unwrap(), &mut out);
    (result, String::from_utf8(out).unwrap())
}

/// An `out` that refuses every write.
struct Refuses;

impl std::io::Write for Refuses {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("sink refused"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn began_a_run(fake: &Fake) -> bool {
    fake.calls().iter().any(|(call, _)| *call == "begin_run")
}

#[skuld::test]
fn run_of_a_service_is_not_a_task() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();

    let (result, out) = run_of(&fake, "frpc");

    let e = result.expect_err("a service has no runs");
    assert_eq!(
        e.to_string(),
        "`frpc` is a service, not a task: `run` applies only to a task"
    );
    assert!(!began_a_run(&fake));
    assert_eq!(out, "");
}

#[skuld::test]
fn run_of_an_id_that_is_not_installed_is_not_installed() {
    let (result, _) = run_of(&Fake::new(), "ghost");

    assert!(matches!(result, Err(Error::NotInstalled { .. })), "{result:?}");
}

#[skuld::test]
fn run_of_an_unusable_blob_is_its_error() {
    let fake = Fake::new();
    fake.seed_unusable("frpc");

    let (result, _) = run_of(&fake, "frpc");

    assert!(matches!(result, Err(Error::Kept(_))), "{result:?}");
    assert!(!began_a_run(&fake));
}

#[skuld::test]
fn run_of_a_running_task_is_already_running_and_sends_nothing() {
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_state("nightly", State::Running);
    let reservations = fake.prepared().len();

    let (result, out) = run_of(&fake, "nightly");

    let e = result.expect_err("a run in flight is not joined");
    assert_eq!(
        e.to_string(),
        "`nightly` is already running: `run` needs an idle task (`goetia daemon stop nightly` ends the run in flight)"
    );
    assert!(!e.is_indeterminate());
    assert!(!began_a_run(&fake), "nothing was requested");
    assert_eq!(fake.prepared().len(), reservations, "nothing was reserved either");
    assert_eq!(out, "");
}

#[skuld::test]
fn run_of_an_unknown_state_is_refused() {
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_state("nightly", State::Unknown);

    let (result, _) = run_of(&fake, "nightly");

    let e = result.expect_err("the state is not established");
    assert_eq!(
        e.to_string(),
        "the manager does not say whether `nightly` is running, so `run` did not start it"
    );
    assert!(e.is_indeterminate());
    assert!(!began_a_run(&fake));
}

#[skuld::test]
fn kind_is_the_installed_blobs_and_reads_no_status() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_live_status_fails("nightly", || Error::NotRunning {
        id: "nightly".to_string(),
    });
    fake.seed_unusable("broken");

    let kind = |id: &str| fake.kind(&Id::try_from(id).unwrap());

    assert_eq!(kind("frpc").unwrap(), DaemonKind::Service);
    assert_eq!(kind("nightly").unwrap(), DaemonKind::Task);
    assert!(matches!(kind("broken"), Err(Error::Kept(_))));
    assert!(matches!(kind("ghost"), Err(Error::NotInstalled { .. })));
}

/// A start answers the kind it started, read from the same ownership read, or `None` where the
/// definition does not decode (which does not stop it).
#[skuld::test]
fn start_answers_the_kind_it_started() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_unusable("broken");

    let start = |id: &str| ServiceManager::start(&fake, &Id::try_from(id).unwrap(), Budget::DEFAULT);

    assert_eq!(start("frpc").unwrap(), Some(DaemonKind::Service));
    assert_eq!(start("nightly").unwrap(), Some(DaemonKind::Task));
    assert_eq!(start("broken").unwrap(), None);
}

// the log of a start ==================================================================================================

/// `frpc`, installed, whose start does not start and whose log gained one line.
fn not_starting() -> Fake {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_start_not_started("frpc", false);
    fake.seed_start_log("frpc", a_log());
    fake
}

fn a_log() -> LogTail {
    LogTail(vec![Excerpt::Lines {
        place: LogPlace::File("/var/log/frpc.log".into()),
        lines: vec![Line::new(b"why".to_vec(), 3)],
        emptied: false,
    }])
}

fn start_frpc(fake: &Fake, budget: Budget) -> Result<Option<DaemonKind>> {
    ServiceManager::start(fake, &Id::try_from("frpc").unwrap(), budget)
}

/// The mark is read before the start is sent, so that nothing the start added is missed.
#[skuld::test]
fn a_start_that_did_not_start_carries_what_its_log_gained() {
    let alone = not_starting();
    let prepared = not_starting();
    for (fake, failed) in [
        (&alone, start_frpc(&alone, Budget::DEFAULT).unwrap_err()),
        (
            &prepared,
            prepared
                .prepare(&[Step::Start], Budget::DEFAULT)
                .unwrap()
                .start(&Id::try_from("frpc").unwrap(), Budget::DEFAULT)
                .unwrap_err(),
        ),
    ] {
        assert!(matches!(failed.cause(), Error::NotStarted { .. }), "{failed:?}");
        let log = failed.log_tail().expect("the start's log");
        assert!(
            matches!(&log.0[..], [Excerpt::Lines { lines, .. }] if lines[0].bytes == b"why"),
            "{log:?}"
        );
        assert_eq!(
            fake.log_reads(),
            [("mark", "frpc".to_string(), 0), ("since", "frpc".to_string(), 0)]
        );
    }
}

/// The caller's budget covers the whole verb: what the mark spends is not there for the start, nor for the read. A
/// budget with no bound bounds none of them.
#[skuld::test]
fn a_starts_log_reads_and_its_wait_are_under_one_deadline() {
    for (budget, bounded) in [(Budget::DEFAULT, true), (Budget::Unbounded, false)] {
        let fake = not_starting();

        start_frpc(&fake, budget).unwrap_err();

        let deadlines = fake.start_deadlines();
        let (asked, deadlines): (Vec<_>, Vec<_>) = deadlines.into_iter().unzip();
        assert_eq!(asked, ["mark", "start", "since"], "{budget:?}");
        assert!(
            deadlines.iter().all(|deadline| *deadline == deadlines[0]),
            "{budget:?}: {deadlines:?}"
        );
        assert_eq!(deadlines[0].at().is_some(), bounded, "{budget:?}");
    }
}

/// A backend that reads no log adds nothing to the failure.
#[skuld::test]
fn a_start_that_did_not_start_with_no_log_to_read_is_as_it_was() {
    let fake = not_starting();
    fake.seed_start_log("frpc", LogTail::default());

    let failed = start_frpc(&fake, Budget::DEFAULT).unwrap_err();

    assert!(matches!(failed, Error::NotStarted { .. }), "{failed:?}");
}

/// Only a start seen to fail has its log read: `log_since` of the Fake fails the test where it is not seeded.
#[skuld::test]
fn a_start_with_any_other_end_reads_no_log() {
    let started = Fake::new();
    let stalled = Fake::new();
    stalled.seed_start_stalls("frpc");
    let in_doubt = Fake::new();
    in_doubt.seed_start_in_doubt("frpc");
    for (fake, ends_well) in [(started, true), (stalled, false), (in_doubt, false)] {
        fake.install(&mk("frpc"), false).unwrap();

        let ended = start_frpc(&fake, Budget::DEFAULT);

        assert_eq!(ended.is_ok(), ends_well, "{ended:?}");
        assert_eq!(fake.log_reads(), [("mark", "frpc".to_string(), 0)], "{ended:?}");
    }
}

/// Neither learns of a failure, so neither pays for a mark.
#[skuld::test]
fn a_start_that_does_not_wait_and_a_tasks_start_mark_no_log() {
    for budget in [Budget::Immediate, Budget::Bounded(Duration::ZERO)] {
        let fake = not_starting();
        start_frpc(&fake, budget).unwrap();
        assert!(fake.log_reads().is_empty(), "{budget:?}");
    }

    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    ServiceManager::start(&fake, &Id::try_from("nightly").unwrap(), Budget::DEFAULT).unwrap();
    assert!(fake.log_reads().is_empty());
}

/// Its kind is not known, and a service's failure must not lose its log for that.
#[skuld::test]
fn a_start_of_a_definition_that_does_not_decode_marks_its_log() {
    let fake = Fake::new();
    fake.seed_unusable("broken");
    ServiceManager::start(&fake, &Id::try_from("broken").unwrap(), Budget::DEFAULT).unwrap();
    assert_eq!(fake.log_reads(), [("mark", "broken".to_string(), 0)]);
}

/// `run` needs the task's state and nothing else `status` reads: a read that fails for another part of
/// the status (its last run, its timer) must not refuse a run.
#[skuld::test]
fn run_reads_the_tasks_state_and_not_its_whole_status() {
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_live_status_fails("nightly", || Error::NotRunning {
        id: "nightly".to_string(),
    });

    let (result, _) = run_of(&fake, "nightly");

    assert_eq!(result.expect("the task is idle"), crate::manager::Exit::Code(0));
    assert!(fake.calls().contains(&("task_state", "nightly".to_string())));
}

#[skuld::test]
fn run_of_an_idle_task_follows_the_run_it_began() {
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_run_exit("nightly", Exit::Signal(15));

    let (result, _) = run_of(&fake, "nightly");

    assert_eq!(result.unwrap(), Exit::Signal(15));
    assert!(began_a_run(&fake));
    assert_eq!(
        fake.prepared().last(),
        Some(&(vec![Step::Start], Budget::Immediate)),
        "the run reserves as a start that does not wait"
    );
}

#[skuld::test]
fn run_streams_what_the_run_wrote_after_the_start_request() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    std::fs::write(&log, "an earlier run\n").unwrap();
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_run_writes("nightly", &log, "this run\n");

    let (result, out) = run_of(&fake, "nightly");

    assert_eq!(result.unwrap(), Exit::Code(0));
    assert_eq!(out, "this run\n");
}

/// `begin_run` writes to the same `out` the run's output goes to, before the run's own lines.
#[skuld::test]
fn run_hands_out_to_begin_run_as_its_notes_writer() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_run_note("nightly", "note: from begin_run\n");
    fake.seed_run_writes("nightly", &log, "this run\n");

    let (result, out) = run_of(&fake, "nightly");

    assert_eq!(result.unwrap(), Exit::Code(0));
    assert_eq!(out, "note: from begin_run\nthis run\n");
}

/// A run whose marker the log never held shows the note, and its exit is the run's, untouched.
#[skuld::test]
fn a_run_whose_marker_is_missing_is_a_note_and_its_real_exit() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_run_writes("nightly", &log, "a line that is nobody's run\n");
    fake.seed_run_marker("nightly", "goetia-run", "goetia-run 0123456789abcdef0123456789abcdef");
    fake.seed_run_exit("nightly", Exit::Code(3));

    let (result, out) = run_of(&fake, "nightly");

    assert_eq!(result.unwrap(), Exit::Code(3));
    assert!(out.starts_with("note: the marker line of this run is not in "), "{out}");
    assert!(!out.contains("nobody's"), "{out}");
}

/// The wait found no exit: its error is the result, and no note about a marker comes beside it.
#[skuld::test]
fn a_run_whose_exit_is_not_recorded_shows_no_marker_note() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("job.log");
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_run_writes("nightly", &log, "a line that is nobody's run\n");
    fake.seed_run_marker("nightly", "goetia-run", "goetia-run 0123456789abcdef0123456789abcdef");
    fake.seed_run_wait_fails("nightly", || Error::RunUnrecorded {
        id: "nightly".to_string(),
        reason: "no record (seeded)".to_string(),
        source: None,
    });

    let (result, out) = run_of(&fake, "nightly");

    assert!(matches!(result, Err(Error::RunUnrecorded { .. })), "{result:?}");
    assert_eq!(out, "");
}

#[skuld::test]
fn a_failed_begin_run_is_the_error() {
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_begin_run_fails("nightly", || Error::RunNotStarted {
        id: "nightly".to_string(),
        reason: "the manager refused (seeded)".to_string(),
    });

    let (result, _) = run_of(&fake, "nightly");

    let e = result.expect_err("no run began");
    assert_eq!(e.to_string(), "`nightly` did not run: the manager refused (seeded)");
    // `run` returned, so the thread made for the wait was joined; it had no run to wait for.
    assert!(!fake.calls().iter().any(|(call, _)| *call == "wait_run"));
}

#[skuld::test]
fn a_failing_stream_still_waits_for_the_run() {
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_run_exit("nightly", Exit::Code(3));

    let result = fake.run(&Id::try_from("nightly").unwrap(), &mut Refuses);

    assert!(result.is_err());
    assert!(
        fake.calls().iter().any(|(call, _)| *call == "wait_run"),
        "the run was waited for although showing its output failed: {:?}",
        fake.calls()
    );
}

/// Both failed: the exit could not be established and the output could not be shown. Neither hides the
/// other, and the exit class is the wait's when it left the outcome open (`4`): `Both` alone is
/// indeterminate only when both halves are.
#[skuld::test]
fn a_wait_error_and_a_stream_error_are_both_reported_and_an_open_outcome_stays_open() {
    fn unrecorded() -> Error {
        Error::RunUnrecorded {
            id: "nightly".to_string(),
            reason: "no record (seeded)".to_string(),
            source: None,
        }
    }
    fn in_doubt() -> Error {
        Error::RequestInDoubt {
            request: "systemctl start nightly.service".to_string(),
            reached: true,
            note: None,
            source: Box::new(std::io::Error::other("no journal (seeded)")),
        }
    }
    fn not_started() -> Error {
        Error::RunNotStarted {
            id: "nightly".to_string(),
            reason: "the manager refused (seeded)".to_string(),
        }
    }
    for (what, wait, indeterminate) in [
        ("an unrecorded exit", unrecorded as fn() -> Error, true),
        ("a lost journal", in_doubt, true),
        ("a run that did not start", not_started, false),
    ] {
        let fake = Fake::new();
        fake.install(&a_task("nightly"), false).unwrap();
        fake.seed_run_wait_fails("nightly", wait);

        let e = fake
            .run(&Id::try_from("nightly").unwrap(), &mut Refuses)
            .expect_err("neither the exit nor the output");

        let report = e.report().to_string();
        assert!(
            report.contains("sink refused"),
            "{what}: the output's failure is said: {report}"
        );
        assert!(
            report.contains(&wait().report().to_string()),
            "{what}: the wait's failure is said: {report}"
        );
        assert_eq!(e.is_indeterminate(), indeterminate, "{what}: {report}");
    }
}

/// An `out` that refuses every write with the OS error `code`.
struct RefusesWith(i32);

impl std::io::Write for RefusesWith {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from_raw_os_error(self.0))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An open outcome stays open when the output failed too, and the output's failure is said once, in the
/// words it always was, as one the one search reaches. The wait is the failure's source.
#[skuld::test]
fn the_output_that_also_failed_is_a_cause_found_beside_an_open_wait() {
    use crate::error::error_tests::finds_os_code;

    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_run_wait_fails("nightly", || Error::RequestInDoubt {
        request: "systemctl start nightly.service".to_string(),
        reached: true,
        note: None,
        source: Box::new(std::io::Error::from_raw_os_error(5)),
    });

    let e = fake
        .run(&Id::try_from("nightly").unwrap(), &mut RefusesWith(7))
        .expect_err("neither the exit nor the output");

    assert!(e.is_indeterminate(), "{e:?}");
    assert!(finds_os_code(&e, 5), "the wait's cause: {e:?}");
    assert!(finds_os_code(&e, 7), "the output's cause: {e:?}");
    let report = e.report().to_string();
    assert!(
        report.starts_with("goetia could not show the output of `nightly` either: "),
        "{report}"
    );
    assert_eq!(report.matches("(os error 7)").count(), 1, "{report}");
}

#[skuld::test]
fn a_stream_error_after_a_good_wait_names_the_exit() {
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    fake.seed_run_exit("nightly", Exit::Code(3));

    let e = fake
        .run(&Id::try_from("nightly").unwrap(), &mut Refuses)
        .expect_err("the output could not be shown");

    assert!(matches!(e, Error::Step { .. }), "{e:?}");
    assert!(e.to_string().contains("`nightly`"), "{e}");
    assert!(e.to_string().contains("exit code 3"), "{e}");
    assert!(
        e.report().to_string().contains("sink refused"),
        "the cause is kept: {}",
        e.report()
    );
}

// enable ==============================================================================================================

const NOTHING_TO_ARM: &str =
    "daemon `nightly`: `schedule` is missing, so there is nothing to arm: `enable` applies to a task with a schedule";

fn enabled(fake: &Fake, id: &str) -> bool {
    fake.status(&Id::try_from(id).unwrap()).unwrap().common().enabled
}

#[skuld::test]
fn enable_of_a_task_without_schedule_is_refused_before_any_backend_call() {
    let fake = Fake::new();
    fake.install(&an_unscheduled_task("nightly"), false).unwrap();
    let id = Id::try_from("nightly").unwrap();

    let e = ServiceManager::enable(&fake, &id).expect_err("nothing to arm");

    assert_eq!(e.to_string(), NOTHING_TO_ARM);
    assert!(!enabled(&fake, "nightly"), "the backend was never asked");

    let mut sequence = fake.prepare(&[], Budget::DEFAULT).unwrap();
    let e = sequence.enable(&id).expect_err("nothing to arm");
    assert_eq!(e.to_string(), NOTHING_TO_ARM);
    assert!(!enabled(&fake, "nightly"), "nor from a sequence");
}

#[skuld::test]
fn enable_of_a_scheduled_task_reaches_the_backend() {
    let fake = Fake::new();
    fake.install(&a_task("nightly"), false).unwrap();
    let id = Id::try_from("nightly").unwrap();

    ServiceManager::enable(&fake, &id).unwrap();
    assert!(enabled(&fake, "nightly"));

    ServiceManager::disable(&fake, &id).unwrap();
    let mut sequence = fake.prepare(&[], Budget::DEFAULT).unwrap();
    sequence.enable(&id).unwrap();
    assert!(enabled(&fake, "nightly"));
}

#[skuld::test]
fn enable_of_a_service_and_of_an_unusable_blob_is_not_judged_by_a_schedule() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_unusable("odd");
    assert!(!fake.is_enabled("frpc") && !fake.is_enabled("odd"));

    ServiceManager::enable(&fake, &Id::try_from("frpc").unwrap()).unwrap();
    ServiceManager::enable(&fake, &Id::try_from("odd").unwrap()).unwrap();

    assert!(fake.is_enabled("frpc"), "the service is enabled");
    assert!(fake.is_enabled("odd"), "the unusable blob is enabled");
}

/// One of the two ways to `enable`.
type Enable = fn(&Fake, &Id) -> Result<()>;

/// `enable` alone, and in a sequence.
const ENABLES: [(&str, Enable); 2] = [
    ("alone", |fake, id| ServiceManager::enable(fake, id)),
    ("in a sequence", |fake, id| {
        fake.prepare(&[], Budget::DEFAULT).unwrap().enable(id)
    }),
];

/// A backend that had to wait for `enable` (a person types a password) says so, and the daemon is read and judged
/// again: what was read before the wait decides nothing.
#[skuld::test]
fn an_enable_that_waited_goes_by_what_is_installed_after_the_wait() {
    let id = Id::try_from("nightly").unwrap();
    let changed = crate::testing::task(
        "nightly",
        vec![crate::spec::test_support::program("other")],
        Some("0 4 * * *"),
    );
    let while_waiting = |text: Option<String>| {
        let fake = Fake::new();
        fake.install(&a_task("nightly"), false).unwrap();
        fake.seed_enable_interloper("nightly", text);
        fake
    };
    for (way, enable) in ENABLES {
        let removed = enable(&while_waiting(None), &id).expect_err(way);
        assert!(matches!(removed, Error::NotInstalled { .. }), "{way}: {removed:?}");

        let fake = while_waiting(Some(generate(&an_unscheduled_task("nightly"))));
        let unscheduled = enable(&fake, &id).expect_err(way);
        assert_eq!(unscheduled.to_string(), NOTHING_TO_ARM, "{way}");
        assert!(!enabled(&fake, "nightly"), "{way}");

        let fake = while_waiting(Some(generate(&changed)));
        enable(&fake, &id).expect(way);
        assert!(enabled(&fake, "nightly"), "{way}");
        assert_eq!(
            fake.preview_install(&changed).unwrap(),
            Outcome::UpToDate,
            "{way}: the change is kept"
        );
    }
}

/// As [`an_enable_that_waited_goes_by_what_is_installed_after_the_wait`], for `disable`.
#[skuld::test]
fn a_disable_that_waited_goes_by_what_is_installed_after_the_wait() {
    let id = Id::try_from("nightly").unwrap();
    let unscheduled = an_unscheduled_task("nightly");
    let while_waiting = |text: Option<String>| {
        let fake = Fake::new();
        fake.install(&a_task("nightly"), false).unwrap();
        ServiceManager::enable(&fake, &id).unwrap();
        fake.seed_enable_interloper("nightly", text);
        fake
    };

    let removed = ServiceManager::disable(&while_waiting(None), &id).unwrap_err();
    assert!(matches!(removed, Error::NotInstalled { .. }), "{removed:?}");

    let fake = while_waiting(Some(generate(&unscheduled)));
    ServiceManager::disable(&fake, &id).unwrap();
    assert!(!enabled(&fake, "nightly"));
    assert_eq!(
        fake.preview_install(&unscheduled).unwrap(),
        Outcome::UpToDate,
        "the change is kept"
    );
}

// The wait of a stop that names none ==================================================================================

/// The budget the one reservation of the last verb was made under.
fn reserved_under(fake: &Fake) -> Budget {
    fake.prepared().last().expect("a reservation").1
}

#[skuld::test]
fn a_stop_that_names_no_budget_reserves_and_waits_for_the_daemons_own_stop() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    let id = Id::try_from("frpc").unwrap();

    ServiceManager::stop(&fake, &id, None).unwrap();

    // The default `stop-action`: SIGTERM, 30s to answer it, and the teardown margin.
    assert_eq!(reserved_under(&fake), Budget::Bounded(Duration::from_secs(40)));
}

#[skuld::test]
fn a_stop_that_names_a_budget_keeps_it_whatever_the_daemons_stop_action_says() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    let id = Id::try_from("frpc").unwrap();

    ServiceManager::stop(&fake, &id, Some(Budget::Immediate)).unwrap();

    assert_eq!(reserved_under(&fake), Budget::Immediate);
}

/// The report a stop that names no wait returns for a definition that will not decode, whole: what was
/// refused and why, the decode failure, and the flags that run the stop. Through the real `stop_budget`.
#[skuld::test]
fn a_stop_of_a_definition_that_will_not_decode_names_no_budget_reports_what_was_refused_and_the_flags() {
    let fake = Fake::new();
    fake.seed_unusable("odd");
    let id = Id::try_from("odd").unwrap();

    let e = ServiceManager::stop(&fake, &id, None).expect_err("no stop action to wait by");

    let Error::StopActionUnreadable { source, .. } = &e else {
        panic!("{e:?}");
    };
    // The kept failure's own text, each link of its chain, as the report writes them; the remedy follows a
    // sentence end.
    let kept_failure = std::iter::successors(Some(&**source as &dyn std::error::Error), |e| e.source())
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join(": ");
    let kept_failure = kept_failure.trim_end_matches(['.', '!', '?']);
    assert_eq!(
        e.report().to_string(),
        format!(
            "the stop was refused and nothing was sent: with no `--timeout` or `--no-timeout` the wait comes from \
             the daemon's stop action, which could not be taken from its installed definition: {kept_failure}. Pass \
             `--timeout <duration>` or `--no-timeout` to name the wait yourself."
        )
    );
    assert!(!e.is_indeterminate());
    assert!(fake.prepared().is_empty(), "nothing was reserved");

    ServiceManager::stop(&fake, &id, Some(Budget::DEFAULT)).expect("a stop that names its wait");
}

/// The decode failure under the refusal is the one the snapshot kept, the failure `kind` reports for it.
#[skuld::test]
fn a_stop_budget_refusal_carries_the_failure_the_snapshot_kept() {
    let fake = Fake::new();
    fake.seed_unusable("odd");
    let id = Id::try_from("odd").unwrap();
    let Ok(ReadOutcome::Marked(snapshot)) = Backend::read(&fake, &id) else {
        panic!("a marked entry");
    };

    let Err(Error::Kept(by_kind)) = kind_of(&snapshot) else {
        panic!("the kept decode failure");
    };
    let e = stop_budget(&snapshot, None).expect_err("no stop action to wait by");

    match &e {
        Error::StopActionUnreadable { id, source } => {
            assert_eq!(id, "odd");
            assert!(
                matches!(&**source, Error::Kept(by_stop) if Arc::ptr_eq(by_stop, &by_kind)),
                "{e:?}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        e.remedy(),
        Some("Pass `--timeout <duration>` or `--no-timeout` to name the wait yourself.")
    );
}

/// The same through a sequence, which has spent no step when the stop cannot resolve its wait.
#[skuld::test]
fn a_sequences_stop_of_a_definition_that_will_not_decode_names_no_budget_is_refused_with_the_flags_that_run_it() {
    let fake = Fake::new();
    fake.seed_unusable("odd");
    let id = Id::try_from("odd").unwrap();
    let mut sequence = fake.prepare(&[Step::Stop], Budget::DEFAULT).unwrap();

    let e = sequence.stop(&id, None).expect_err("no stop action to wait by");

    assert!(
        matches!(&e, Error::StopActionUnreadable { source, .. } if matches!(**source, Error::Kept(_))),
        "{e:?}"
    );
    assert!(e.remedy().is_some_and(|r| r.contains("--no-timeout")), "{e:?}");
    sequence
        .stop(&id, Some(Budget::DEFAULT))
        .expect("the step is still unspent");
}

/// A sequence's stop resolves its wait from the snapshot it reads: the fake's stalled stop reports the budget
/// it was given as the time it waited.
#[skuld::test]
fn a_sequences_stop_that_names_no_budget_waits_for_the_daemons_own_stop() {
    let fake = Fake::new();
    fake.install(&mk("frpc"), false).unwrap();
    fake.seed_stop_stalls("frpc");
    let id = Id::try_from("frpc").unwrap();
    let mut sequence = fake.prepare(&[Step::Stop], Budget::DEFAULT).unwrap();

    let e = sequence.stop(&id, None).expect_err("a stalled stop");

    assert!(
        matches!(e, Error::WaitTimeout { waited, .. } if waited == Duration::from_secs(40)),
        "{e:?}"
    );
}
