//! Pure unit tests: no real SCM/registry access, so these run unelevated
//! alongside every other `#[skuld::test]` in the library. Elevated behavior
//! (everything that actually talks to SCM) is covered by
//! `tests/scm_integration.rs` instead.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use super::*;
use crate::backend::scm::parameters::Stray;
use crate::backend::scm::test_support::{SHIM_HEX, blob_of};
use crate::error::{AccountKey, PromptAbsence, PromptError};
use crate::manager::{RunInFlight, ServiceManager};
use crate::message::{Label, Message, Styling};
use crate::shim::{CheckPermissions, HostCommand, SweepFailure};
use crate::spec::{AccountId, DaemonFields, DaemonSpec, Restart, ServiceFields, ServiceSpec, User};
use crate::testing::groups::{Group, scm_group};
use crate::testing::scratch::ScratchKey;
use crate::testing::{FakeProvider, command};
use crate::testing::{base_fields, service_fields};
use windows_sys::Win32::System::Registry::REG_DWORD;

fn dummy_reg(account: Option<&str>) -> ScmRegistration {
    ScmRegistration {
        name: "goetia-test".to_string(),
        display_name: "Goetia Test".to_string(),
        executable: PathBuf::from(r"C:\bin\test.exe"),
        arguments: vec![],
        account: account.map(str::to_string),
        failure_actions: None,
        preshutdown: None,
        environment: vec![],
        parameters: BTreeMap::new(),
        stray_parameters: Vec::new(),
    }
}

#[skuld::test]
fn a_services_account_is_found_without_the_service() {
    use crate::backend::scm::sid::{sid_display, sid_from_parts};
    use crate::elevation::test_support::process_user_sid;

    let sid = |account: Option<&str>, written| service_account(&dummy_reg(account), written).unwrap().sid().clone();
    assert_eq!(sid(None, None), sid_from_parts(5, &[18]));
    assert_eq!(sid(Some(r"NT AUTHORITY\LocalService"), None), sid_from_parts(5, &[19]));
    let virtual_account = sid(Some(r"NT SERVICE\goetia-not-installed-yet"), None);
    assert_eq!(
        (virtual_account[7], virtual_account[1]),
        (5, 6),
        "S-1-5-80-... with five more"
    );

    let token = process_user_sid();
    let written = sid_display(&token);
    let name = identity::account_name_of_sid(&token).expect("the token user has a name");
    match service_account(&dummy_reg(Some(&name)), Some(identity::Written::Sid(&written))) {
        Ok(found) => assert_eq!(*found.sid(), token),
        Err(refused) => assert!(refused.to_string().contains("is not a user account"), "{refused}"),
    }
}

#[skuld::test]
fn map_state_maps_running_and_stopped_directly() {
    assert_eq!(map_state(WinState::Running), State::Running);
    assert_eq!(map_state(WinState::Stopped), State::Stopped);
}

#[skuld::test]
fn map_state_maps_pending_and_paused_to_unknown() {
    for s in [
        WinState::StartPending,
        WinState::StopPending,
        WinState::ContinuePending,
        WinState::PausePending,
        WinState::Paused,
    ] {
        assert_eq!(map_state(s), State::Unknown, "{s:?} should map to Unknown");
    }
}

#[skuld::test]
fn create_maps_no_account_to_null_for_local_system() {
    // `CreateServiceW(NULL)` means LocalSystem -- `windows-service` passes
    // `account_name: None` through as null, which is exactly what's wanted
    // here. `current_start_type: None` signals "create".
    let info = service_info(&dummy_reg(None), None, None, None);
    assert_eq!(info.account_name, None);
    assert_eq!(info.start_type, ServiceStartType::OnDemand);
}

#[skuld::test]
fn update_spells_out_local_system_explicitly() {
    // `ChangeServiceConfigW(NULL)` means "leave the account unchanged", not
    // LocalSystem -- see `service_info`'s doc comment. A desired
    // `LocalSystem` on the update path must therefore be the literal string.
    let info = service_info(&dummy_reg(None), None, None, Some(ServiceStartType::OnDemand));
    assert_eq!(info.account_name.as_deref(), Some(std::ffi::OsStr::new("LocalSystem")));
}

#[skuld::test]
fn a_real_account_is_passed_through_on_both_paths() {
    for current_start_type in [None, Some(ServiceStartType::OnDemand)] {
        let info = service_info(&dummy_reg(None), Some(r".\svc-account"), None, current_start_type);
        assert_eq!(
            info.account_name.as_deref(),
            Some(std::ffi::OsStr::new(r".\svc-account")),
            "current_start_type={current_start_type:?}"
        );
    }
}

#[skuld::test]
fn password_is_only_attached_when_given() {
    let with_password = service_info(&dummy_reg(None), Some("svc"), Some("hunter2".to_string()), None);
    assert_eq!(
        with_password.account_password.as_deref(),
        Some(std::ffi::OsStr::new("hunter2"))
    );

    let without_password = service_info(&dummy_reg(None), Some("svc"), None, None);
    assert_eq!(without_password.account_password, None);
}

#[skuld::test]
fn create_always_uses_demand_start() {
    let info = service_info(&dummy_reg(None), None, None, None);
    assert_eq!(info.start_type, ServiceStartType::OnDemand);
}

#[skuld::test]
fn update_preserves_whatever_start_type_is_already_live() {
    // A routine spec-driven update must not silently undo a prior `enable`
    // (SERVICE_AUTO_START) or `disable` (SERVICE_DEMAND_START) -- `windows-service`'s
    // `change_config` always sends a real `dwStartType`, never
    // `SERVICE_NO_CHANGE`, so `service_info` must restate whatever
    // `current_start_type` already says.
    for start_type in [ServiceStartType::OnDemand, ServiceStartType::AutoStart] {
        let info = service_info(&dummy_reg(None), None, None, Some(start_type));
        assert_eq!(info.start_type, start_type);
    }
}

#[skuld::test]
fn is_not_found_matches_only_error_service_does_not_exist() {
    let not_found = windows_service::Error::Winapi(std::io::Error::from_raw_os_error(1060));
    assert!(is_not_found(&not_found));

    let access_denied = windows_service::Error::Winapi(std::io::Error::from_raw_os_error(5));
    assert!(!is_not_found(&access_denied));
}

// undetermined ========================================================================================================

/// The substance `manager::fake`'s own `Error::Undetermined` carries, asserted of this backend's
/// constructor — as `the_launchd_undetermined_recovery_names_both_causes_and_not_uninstall` asserts
/// it of launchd's. The three describe one condition and must agree about it without sharing a
/// function. Split across the cause rather than crammed into one sentence — elevation is advice only
/// a permission boundary earns, and offering it for a failing disk sends the reader somewhere
/// useless — so "both causes" means the pair covers both, one each. Never `uninstall`, in any of
/// them: that is `Outcome::RefuseUnusable`'s remedy, and it certifies the ownership this read
/// never established.
#[skuld::test]
fn the_scm_undetermined_recovery_names_both_causes_and_not_uninstall() {
    // 1117 is ERROR_IO_DEVICE: a read that did not complete for a reason no amount of privilege
    // fixes, so the class must not be keyed on the denial even though the advice is.
    for (raw, wants_elevation) in [(ERROR_ACCESS_DENIED as i32, true), (1117, false)] {
        let e = windows_service::Error::Winapi(std::io::Error::from_raw_os_error(raw));
        let Error::Undetermined { id, reason, recovery } = service_undetermined("x", "open service `x`", e) else {
            panic!("{raw}: every non-`is_not_found` failure is undetermined, not just a denial");
        };

        assert_eq!(id, "x");
        let reason = reason.report().to_string();
        assert!(reason.contains("open service `x`"), "{raw}: {reason}");
        assert_eq!(
            recovery,
            if wants_elevation {
                "Run the command as Administrator"
            } else {
                "Resolve that failure and run the command again"
            }
            .into(),
            "{raw}"
        );
    }
}

/// An open made after `read` established that the id is installed and goetia's is an ordinary
/// failure of the verb, exit `1`: `Undetermined` would say goetia does not know what is installed
/// there, and exit `4`. No failure advises elevation, since the CLI's gate has already run.
#[skuld::test]
fn an_open_refused_after_ownership_is_an_ordinary_failure_of_the_verb() {
    for (raw, denied) in [(ERROR_ACCESS_DENIED as i32, true), (1117, false)] {
        let e = std::io::Error::from_raw_os_error(raw);
        let err = open_refused("enable", "service `x`", "open service `x` to enable it", e);

        assert!(
            !matches!(err.cause(), Error::Undetermined { .. }),
            "{raw}: ownership was established before this open: {err:?}"
        );
        assert!(!err.is_indeterminate(), "{raw}: a refusal is not an answer in doubt");
        assert_eq!(err.raw_os_error(), Some(raw), "{raw}: the cause is kept");

        let report = err.report().to_string();
        assert!(report.contains("open service `x` to enable it"), "{raw}: {report}");
        assert_eq!(
            report.contains("`enable` was denied access to service `x`"),
            denied,
            "{raw}: {report}"
        );
        assert!(!report.contains("Administrator"), "{raw}: {report}");
    }
}

/// A denial that the failed SeDebugPrivilege step is told after is still a denial: the open's code is the
/// pair's, as the pair's `raw_os_error` says.
#[skuld::test]
fn a_denied_open_that_a_failed_privilege_step_is_told_after_is_named_a_denial() {
    let denied = std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32);
    let step = std::io::Error::from_raw_os_error(1300);
    let e = crate::error::debug_privilege_also_failed(denied, step);

    let err = open_refused("kill", "service `x`", "open service `x` to kill it", e);

    let report = err.report().to_string();
    assert!(report.contains("`kill` was denied access to service `x`"), "{report}");
    assert_eq!(err.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32), "{report}");
}

#[skuld::test]
fn is_access_denied_matches_only_error_access_denied() {
    let denied = windows_service::Error::Winapi(std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32));
    assert!(is_access_denied(&denied));

    let not_found = windows_service::Error::Winapi(std::io::Error::from_raw_os_error(1060));
    assert!(!is_access_denied(&not_found));

    assert!(!is_access_denied(&windows_service::Error::LaunchArgumentsNotSupported));
}

/// The variant's own Display names no reason, so the wrapped OS error must be the source.
#[skuld::test]
fn a_winapi_failure_keeps_its_os_error_as_the_source() {
    use std::error::Error as _;

    let e = to_error(
        "open `x`",
        windows_service::Error::Winapi(std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32)),
    );

    let source = e
        .source()
        .and_then(|s| s.downcast_ref::<std::io::Error>())
        .expect("the source is the io::Error");
    assert_eq!(source.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
    assert_eq!(e.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
    assert_eq!(
        e.report().to_string(),
        format!(
            "failed to open `x`: {}",
            std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32)
        )
    );
}

// list's aggregate ====================================================================================================

/// `list` collects one [`Unreadable`] per service it could not read; only the name matters to a
/// caller about to assert on the count, so the cause and the remedy are the denial case's stock
/// pair — what `registry_undetermined` builds for an `ERROR_ACCESS_DENIED`.
fn names(items: &[&str]) -> Vec<Unreadable> {
    items.iter().map(|name| denied(name)).collect()
}

/// What a failed open of `name`'s `Parameters` key was, for [`undetermined`] to wrap.
fn registry_failure(name: &str, cause: &str) -> Error {
    Error::os(
        format!("open HKLM\\...\\{name}\\Parameters"),
        std::io::Error::other(cause.to_string()),
    )
}

/// The [`Unreadable`] a denied `Parameters` read produces, built through the same [`undetermined`]
/// the production path uses so the remedy under test is the one `status` would render, not a copy.
fn denied(name: &str) -> Unreadable {
    unreadable_parts(
        name.to_string(),
        undetermined(name, registry_failure(name, "denied"), true),
    )
}

/// Writes keys under `HKLM\SOFTWARE`, a scratch key standing for `Services`. A marked service's `Parameters` say nothing
/// of what is at the id; a name that is no id has no task or verb to answer for it.
#[skuld::test]
fn a_listing_puts_a_marked_id_aside_and_reads_every_other_service(#[fixture(scm_group)] _group: &Group) {
    let scratch = ScratchKey::new(&format!("listing-{}-root", std::process::id()));
    let root = scratch.create();
    for (name, flag) in [("installed", 0u32), ("marked", 1), ("not an id", 1)] {
        let (key, _) = root.create_subkey(name).expect("create the service key");
        key.set_value("DeleteFlag", &flag).expect("write DeleteFlag");
    }
    let services = ServicesRoot::new(&root);
    let mut listing = ServiceListing::default();

    for name in ["installed", "marked", "not an id", "no-such-service"] {
        listing.add(name.to_owned(), &services);
    }

    assert_eq!(listing.marked, [Id::try_from("marked").unwrap()]);
    let read: Vec<_> = listing.entries.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(read, ["installed", "not an id"]);
    assert!(listing.unreadable.is_empty());
}

/// The count is data, not a diagnostic: it reaches the caller as an entry, whose null name is what
/// obliges every consumer to stop concluding absence (see `Installed::Undetermined`).
#[skuld::test]
fn an_aggregate_undetermined_entry_has_a_null_name_and_names_its_count() {
    match unreadable_aggregate(names(&["alpha", "bravo", "charlie"])) {
        Some(Installed::Undetermined { name, reason }) => {
            assert_eq!(
                name, None,
                "one entry stands for 3 ids, so there is no single id to name"
            );
            assert_eq!(reason, unreadable_notice(3), "the entry carries the notice verbatim");
        }
        other => panic!("services goetia could not classify establish neither presence nor absence: {other:?}"),
    }
}

/// The invariant `Installed::Undetermined` states: *an entry for exactly one known id always names
/// it*. The name is in hand at the call site, and a null one is
/// not a stricter report but a wrong one — it withholds every negative answer about every other id
/// on the host, when the only thing goetia failed to read was this service.
#[skuld::test]
fn an_aggregate_standing_for_one_service_names_it() {
    let one = denied("MsSecFlt");
    match unreadable_aggregate(vec![denied("MsSecFlt")]) {
        Some(Installed::Undetermined { name, reason }) => {
            assert_eq!(name.as_deref(), Some("MsSecFlt"));
            assert_eq!(
                reason,
                named_unreadable_notice(one.detail, one.recovery),
                "the entry carries the notice verbatim"
            );
        }
        other => panic!("one unreadable service is still undetermined, named: {other:?}"),
    }
}

/// The remedy on a named entry is the one the *errno* earned, not the one the common case usually
/// wants. `undetermined` picks between them for `status` — "elevation is advice only a permission
/// boundary earns" is its own doc comment — and a named `list` entry stands for exactly the same
/// single failed read, so it has the same errno in hand and no reason to answer differently. On a
/// corrupt hive on an already-elevated host, `list` and `status <same-id>` both say to fix the disk,
/// not to re-run elevated.
#[skuld::test]
fn a_named_entry_carries_the_remedy_the_errno_earned_not_elevation() {
    let hive = unreadable_parts(
        "MsSecFlt".to_string(),
        undetermined("MsSecFlt", registry_failure("MsSecFlt", "the hive is corrupt"), false),
    );
    let Some(Installed::Undetermined { reason, .. }) = unreadable_aggregate(vec![hive]) else {
        panic!("one unreadable service is undetermined, named");
    };
    let reason = reason.to_string();
    assert!(
        reason.contains("Resolve that failure and run the command again"),
        "a failure that was not a denial gets the remedy `undetermined` chose for it: {reason}"
    );
    assert!(
        !reason.contains("elevated") && !reason.contains("Administrator"),
        "elevation is advice only a permission boundary earns, and this read hit a corrupt hive: {reason}"
    );
}

/// The same claim stated as the identity it rests on: whatever `undetermined` put in `recovery` —
/// which is what `Error::Undetermined`'s `Display` renders for `status` — is what the named `list`
/// entry carries. Pinning containment rather than the wording keeps the two verbs tied together
/// when either sentence is later reworded.
#[skuld::test]
fn a_named_entry_offers_the_same_remedy_status_renders() {
    for access_denied in [true, false] {
        let e = undetermined("MsSecFlt", registry_failure("MsSecFlt", "failed"), access_denied);
        let Error::Undetermined { recovery, .. } = &e else {
            panic!("`undetermined` builds that variant and no other");
        };
        let recovery = recovery.clone();
        let Some(Installed::Undetermined { reason, .. }) =
            unreadable_aggregate(vec![unreadable_parts("MsSecFlt".to_string(), e)])
        else {
            panic!("one unreadable service is undetermined, named");
        };
        let reason = reason.to_string();
        assert!(
            reason.contains(recovery.text()),
            "`list` and `status` answer one condition once (access_denied={access_denied}): {reason}"
        );
    }
}

/// A failure that arrived without a conditioned remedy gets none invented for it. `unreadable_parts`
/// never makes one (`read_parameters` builds every failure through `registry_undetermined`); what
/// this pins is that the aggregate stays honest rather than defaulting to the elevation advice.
#[skuld::test]
fn a_cause_that_carries_no_remedy_is_given_none() {
    let parts = Unreadable {
        name: "MsSecFlt".to_string(),
        detail: Error::os("read the hive", std::io::Error::other("the hive is corrupt")),
        recovery: None,
    };

    let Some(Installed::Undetermined { reason, .. }) = unreadable_aggregate(vec![parts]) else {
        panic!("one unreadable service is undetermined, named");
    };
    let reason = reason.to_string();
    assert!(
        reason.contains("the hive is corrupt"),
        "the cause still travels: {reason}"
    );
    assert!(
        !reason.contains("elevated") && !reason.contains("Administrator"),
        "a remedy this never established must not be invented: {reason}"
    );
}

/// The other half of naming it: the *text* has to be about the service the entry names. The
/// aggregate wording says a daemon may be missing from the list, which is exactly what a named
/// entry has ruled out — nothing is missing, it is right there — and `cli::support` prints this
/// after the name, so the two would contradict each other in one line.
#[skuld::test]
fn a_named_entry_does_not_carry_the_aggregate_claim() {
    let Some(Installed::Undetermined { reason, .. }) = unreadable_aggregate(vec![denied("MsSecFlt")]) else {
        panic!("one unreadable service is undetermined");
    };
    let reason = reason.to_string();
    // The cause is kept: a static sentence says nothing of a real Win32 failure.
    assert!(
        reason.contains(r"failed to open HKLM\...\MsSecFlt\Parameters: denied"),
        "the read that failed is the diagnosable part, and one entry has room for it: {reason}"
    );
    assert!(
        !reason.contains("may be missing"),
        "the entry names the one service it stands for, so nothing is missing from the list: {reason}"
    );
    assert!(
        !reason.contains('\n') && !reason.contains("1 service"),
        "a named entry states its own case rather than counting: {reason}"
    );
    // What it does still have to say: ownership is unknown, not refused, and how to clear it — the
    // denied case's remedy here, since that is the failure `denied` builds.
    assert_eq!(
        reason,
        r"failed to open HKLM\...\MsSecFlt\Parameters: denied, so whether it is one of goetia's is unknown. Run the command as Administrator"
    );
}

/// The `Undetermined` `read_parameters` actually builds is split into the cause and the remedy it
/// chose, without the variant's own `id` prose, which `cli::support` would render a second time
/// after the name it already prints.
#[skuld::test]
fn a_failed_parameters_read_keeps_its_rendered_cause() {
    let carried = unreadable_parts(
        "MsSecFlt".to_string(),
        undetermined(
            "MsSecFlt",
            Error::os(
                r"open HKLM\SYSTEM\CurrentControlSet\Services\MsSecFlt\Parameters",
                std::io::Error::other("denied"),
            ),
            true,
        ),
    );
    assert_eq!(carried.name, "MsSecFlt");
    assert_eq!(
        carried.detail.report().to_string(),
        r"failed to open HKLM\SYSTEM\CurrentControlSet\Services\MsSecFlt\Parameters: denied"
    );
    assert!(
        carried
            .recovery
            .is_some_and(|r| r == "Run the command as Administrator".into()),
        "the remedy the errno earned travels with the cause"
    );
}

/// A failure the read was wrapped in on its way up is looked through: the remedy is the inner
/// `Undetermined`'s, and the wrapper stays around its read.
#[skuld::test]
fn a_wrapped_parameters_read_failure_keeps_the_inner_cause_and_remedy() {
    let wrapped = Error::Step {
        what: "read the parameters".to_string(),
        hints: Vec::new(),
        source: Box::new(undetermined(
            "MsSecFlt",
            Error::os("read the key", std::io::Error::other("unreadable")),
            true,
        )),
    };

    let parts = unreadable_parts("MsSecFlt".to_string(), wrapped);

    assert_eq!(
        parts.detail.report().to_string(),
        "read the parameters: failed to read the key: unreadable"
    );
    assert!(
        parts
            .recovery
            .is_some_and(|r| r == "Run the command as Administrator".into()),
        "the remedy of the inner `Undetermined` travels"
    );
}

/// The other half, and the one an over-eager fix would break: a host every one of whose services
/// goetia read leaves nothing undetermined, so `list` must add no entry and `daemon list` must not
/// exit `4` forever.
#[skuld::test]
fn no_aggregate_entry_is_emitted_when_nothing_was_unreadable() {
    assert!(unreadable_aggregate(Vec::new()).is_none());
}

/// The count covers every read that failed, so it names no cause, and offers elevation only to a command
/// that did not run as Administrator. A named entry has one cause, and the remedy [`undetermined`] chose for it. Both are one sentence and a hint.
#[skuld::test]
fn an_unreadable_notice_says_what_it_stands_for_and_its_remedy_is_a_hint() {
    let denied = denied("MsSecFlt");
    let printed = |reason: Reason| Message::new(Label::Warning, |sink| reason.write_to(sink)).compose(Styling::Plain);
    assert_eq!(
        printed(named_unreadable_notice(denied.detail, denied.recovery)),
        "[WARNING] Failed to open HKLM\\...\\MsSecFlt\\Parameters: denied, so whether it is one of goetia's is \
         unknown.\n\
         Hint: Run the command as Administrator.\n"
    );
    assert_eq!(
        printed(unreadable_notice(3)),
        "[WARNING] 3 services could not be inspected: their registry `Parameters` could not be read. Whether they are \
         goetia's is unknown, so a goetia daemon may be missing from this list.\n\
         Hint: If the command did not run as Administrator, run it as Administrator.\n"
    );
}

/// SCM has the service open, so a registry that finds its key gone disagrees with SCM: the read
/// failed, and the service is neither absent nor foreign.
#[skuld::test]
fn a_service_scm_holds_whose_registry_key_is_gone_is_undetermined_naming_the_key() {
    let Err(Error::Undetermined { id, reason, .. }) =
        held_service("held", registry::RegistryReadOutcome::<Vec<String>>::ServiceGone)
    else {
        panic!("a held service whose key is gone must be undetermined");
    };

    assert_eq!(id, "held");
    let reason = reason.report().to_string();
    assert!(
        reason.contains(r"Services\held"),
        "the reason must name the missing service key: {reason}"
    );
}

#[skuld::test]
fn a_service_scm_holds_with_a_registry_read_is_that_read() {
    let read = held_service("held", registry::RegistryReadOutcome::Read(Parameters::default()));

    assert!(read.is_ok());
}

/// What the `Parameters` of an openable service say about ownership. The snapshot is the map as it
/// was read, so `installed` compares what `read` saw.
#[skuld::test]
fn read_marker_sorts_parameters_into_foreign_and_marked() {
    let spec = blob_of(Protocol::Native).spec;
    let ours = Parameters {
        fields: BTreeMap::from([
            ("Marker".to_string(), crate::blob::MARKER.to_string()),
            ("Schema".to_string(), crate::blob::SCHEMA.to_string()),
            ("Version".to_string(), crate::version().to_string()),
            ("Spec".to_string(), crate::blob::encode(&spec)),
        ]),
        strays: vec![Stray::Subkey { name: vec![0x41] }],
    };
    let torn = Parameters {
        fields: BTreeMap::from([("Marker".to_string(), crate::blob::MARKER.to_string())]),
        strays: Vec::new(),
    };

    let id = Id::try_from("frpc").unwrap();
    assert!(matches!(
        read_marker(Parameters::default(), None),
        ReadOutcome::Foreign { recovery: None }
    ));
    // A `Marker` that is no goetia string reads as a stray, not a field: no marker.
    let mut foreign = Parameters::default();
    foreign.add_value("Marker".encode_utf16().collect(), REG_DWORD, &[1, 0, 0, 0]);
    assert!(matches!(
        read_marker(foreign, None),
        ReadOutcome::Foreign { recovery: None }
    ));
    match read_marker(ours.clone(), None).named(&id, ScmSnapshot::new) {
        ReadOutcome::Marked(snapshot) => {
            assert_eq!(snapshot.id().as_str(), "frpc");
            assert_eq!(snapshot.blob().expect("decoded").spec, spec);
            assert_eq!(snapshot.parameters, ours);
        }
        _ => panic!("a complete marker is goetia's, decoded"),
    }
    match read_marker(torn.clone(), None).named(&id, ScmSnapshot::new) {
        ReadOutcome::Marked(snapshot) => {
            assert!(snapshot.blob().is_err());
            assert_eq!(snapshot.parameters, torn);
        }
        _ => panic!("the marker alone is proof of ownership, decodable or not"),
    }
}

// Install refuses `restart: always` ===================================================================================

fn daemon_spec(restart: crate::spec::Restart) -> DaemonSpec {
    ServiceSpec::new(ServiceFields {
        restart,
        ..base_fields("frpc", vec![r"C:\bin\frpc.exe".to_string()])
    })
    .map(DaemonSpec::from)
    .unwrap()
}

// start's vocabulary --------------------------------------------------------------------------------------------------

/// A start judged strictly because the blob could not be read says why, so the user is not told a
/// `protocol: plain` daemon failed to start in a way that only a managed service's start can.
#[skuld::test]
fn a_failed_start_names_the_blob_read_error_that_made_it_strict() {
    let id = Id::try_from("frpc").unwrap();
    let e = || {
        Error::os(
            "start `frpc`",
            std::io::Error::other("the service stopped with exit code 2"),
        )
    };

    let plain = failed_start(&id, e(), ShimKind::NotShim, None).report().to_string();
    assert!(!plain.contains("blob"), "{plain}");

    let strict = failed_start(
        &id,
        e(),
        ShimKind::NotShim,
        Some(Arc::new(Error::blob("invalid blob JSON: EOF"))),
    )
    .report()
    .to_string();
    assert!(strict.contains("the service stopped with exit code 2"), "{strict}");
    assert!(strict.contains("could not be read"), "{strict}");
    assert!(strict.contains("invalid blob JSON: EOF"), "{strict}");
}

/// A start judged without its blob says so in the words it always did, for each vocabulary it was
/// judged by, and the blob's own failure is one the one search reaches.
#[skuld::test]
fn a_failed_start_judged_without_its_blob_says_so_and_the_blob_is_searched() {
    use crate::error::error_tests::finds_error;

    let id = Id::try_from("frpc").unwrap();
    let start_failed = || {
        Error::os(
            "start `frpc`",
            std::io::Error::other("the service stopped with exit code 2"),
        )
    };
    let tail = ": failed to start `frpc`: the service stopped with exit code 2";

    for (kind, words) in [
        (
            ShimKind::NotShim,
            "its spec blob could not be read, so the start was judged as a `protocol: native` service's",
        ),
        (
            ShimKind::Shim,
            "`frpc`'s spec blob could not be read, so the start was judged as a goetia shim's, by the registered image",
        ),
    ] {
        let said = failed_start(
            &id,
            start_failed(),
            kind,
            Some(Arc::new(Error::blob("invalid blob JSON: EOF"))),
        )
        .report()
        .to_string();
        assert_eq!(
            said,
            format!("{words} (goetia's metadata cannot be used: invalid blob JSON: EOF){tail}"),
            "{kind:?}"
        );

        let failed = failed_start(&id, start_failed(), kind, Some(Arc::new(Error::blob("undecodable"))));
        assert!(
            finds_error(
                &failed,
                |e| matches!(e, Error::Blob { message, .. } if message == "undecodable")
            ),
            "{kind:?}: the blob's failure is found: {failed:?}"
        );
    }
}

/// A wait for the process that failed after goetia's attempt to end it had failed too says both, and
/// only the wait is the failure's cause: the terminate is mentioned, as in a wait that timed out.
#[skuld::test]
fn a_failed_process_wait_after_a_failed_terminate_says_both_and_only_the_wait_is_a_cause() {
    use crate::error::error_tests::finds_os_code;

    let id = Id::try_from("frpc").unwrap();
    let failure = |wait: std::io::Error, terminate: std::io::Error| ProcessWaitFailure {
        wait_failed: wait,
        terminate_failed: Some(Arc::new(terminate)),
    };

    let said = process_wait_failed(
        &id,
        "stop `frpc`".to_string(),
        failure(
            std::io::Error::other("wait denied"),
            std::io::Error::other("terminate denied"),
        ),
    )
    .report()
    .to_string();
    assert_eq!(
        said,
        "`frpc` is stopped, but goetia could not tell that its process exited, and terminating it failed: terminate denied. The wait for it failed: failed to stop `frpc`: wait denied"
    );

    let error = process_wait_failed(
        &id,
        "stop `frpc`".to_string(),
        failure(
            std::io::Error::from_raw_os_error(5),
            std::io::Error::from_raw_os_error(6),
        ),
    );
    assert!(finds_os_code(&error, 5), "{error:?}");
    assert!(!finds_os_code(&error, 6), "{error:?}");
    assert_eq!(error.raw_os_error(), Some(5), "{error:?}");
}

/// A blob that says `restart: always` decodes, and a `protocol: plain` one starts by the shim's vocabulary like
/// any other.
#[skuld::test]
fn a_blob_that_says_always_decodes_and_starts_as_its_kind() {
    let spec = ServiceSpec::new(ServiceFields {
        restart: Restart::Always,
        ..service_fields(blob_of(Protocol::Plain).spec)
    })
    .map(DaemonSpec::from)
    .unwrap();
    // Hand-write the blob: `registration` refuses `always`.
    let parameters = BTreeMap::from([
        ("Marker".to_string(), crate::blob::MARKER.to_string()),
        ("Schema".to_string(), crate::blob::SCHEMA.to_string()),
        ("Version".to_string(), crate::version().to_string()),
        ("Spec".to_string(), crate::blob::encode(&spec)),
    ]);

    let blob = generate::extract(&parameters, &[])
        .expect("the blob decodes")
        .expect("the blob is ours");

    assert_eq!(service_fields(blob.spec.clone()).restart, Restart::Always);
    assert_eq!(shim_answer(Ok(&blob), no_image).kind, ShimKind::Shim);
}

// The generator's refusal at its call sites ---------------------------------------------------------------------------

/// `install` and `preview_install` regenerate the desired registration before anything reads the SCM,
/// so the generator's refusal is reachable without one.
#[skuld::test]
fn install_and_preview_install_refuse_restart_always() {
    let mgr = Scm::new();
    let spec = daemon_spec(Restart::Always);

    for result in [
        mgr.install(&spec, false).map(|_| ()),
        mgr.preview_install(&spec).map(|_| ()),
    ] {
        let err = result.expect_err("`restart: always` must be refused for scm");
        assert!(matches!(err, Error::Invalid { .. }), "{err:?}");
        assert!(err.to_string().contains("restart: always"), "{err}");
    }
}

// The shim provider ---------------------------------------------------------------------------------------------------

fn simple_fields() -> ServiceFields {
    ServiceFields {
        protocol: Protocol::Plain,
        ..base_fields("frpc", vec![r"C:\bin\frpc.exe".to_string()])
    }
}

fn simple_daemon() -> DaemonSpec {
    ServiceSpec::new(simple_fields()).map(DaemonSpec::from).unwrap()
}

#[skuld::test]
fn new_has_no_provider() {
    let mgr = Scm::new();

    let err = mgr.render(&simple_daemon()).expect_err("a simple service needs a host");
    assert!(matches!(err, Error::NoShimProvider), "{err:?}");
    mgr.render(&daemon_spec(Restart::Never))
        .expect("a managed service needs none");
}

/// With no provider there is nothing of the manager's own to sweep, so the retry of an uninstall
/// for an absent id succeeds without taking the machine-wide lock or reading anything: a library
/// caller that is not elevated keeps getting `NotInstalled` from `uninstall`. (A regression would
/// try to create `Global\goetia-shim`, which fails unelevated, and this would be an error.)
#[skuld::test]
fn uninstall_of_an_absent_id_without_a_provider_takes_no_lock() {
    Scm::new()
        .uninstall_absent(&Id::try_from("never-installed").unwrap(), RunInFlight::Stop)
        .expect("nothing to sweep");
}

#[skuld::test]
fn render_names_the_previewed_host_verbatim() {
    let host = HostCommand {
        exe: PathBuf::from(r"C:\app\app.exe"),
        args: vec!["--service-host".to_string()],
    };
    let (provider, _) = FakeProvider::new(host.clone(), host.clone());
    let mgr = Scm::with_shim(provider, CheckPermissions::Disable);

    let reg = mgr.service_render(&simple_daemon()).unwrap();

    assert_eq!((reg.executable, reg.arguments), (host.exe, host.args));
}

#[skuld::test]
fn managed_render_never_touches_the_provider() {
    let (provider, calls) = FakeProvider::new(command(r"C:\app\app.exe"), command(r"C:\app\app.exe"));
    let mgr = Scm::with_shim(provider, CheckPermissions::Disable);

    mgr.render(&daemon_spec(Restart::Never)).unwrap();

    assert_eq!(*calls.lock().unwrap(), Vec::<&str>::new());
}

#[skuld::test]
fn managed_begin_install_takes_no_lock_and_calls_no_provider() {
    let (provider, calls) = FakeProvider::new(command(r"C:\app\app.exe"), command(r"C:\app\app.exe"));
    let mgr = Scm::with_shim(provider, CheckPermissions::Disable);

    let spec = daemon_spec(Restart::Never);
    let desired = mgr.render(&spec).unwrap();

    let scope = mgr.begin_install(&spec, &desired, || Ok(true), &mut ()).unwrap();

    assert!(scope.is_none(), "a managed install holds no lock");
    assert_eq!(*calls.lock().unwrap(), Vec::<&str>::new());
}

/// A prompt no test expects to be asked.
struct NeverAsked;

impl PasswordPrompt for NeverAsked {
    fn ask(&self, request: &PasswordRequest<'_>) -> std::result::Result<String, PromptError> {
        panic!("the password of `{}` was asked for", request.account)
    }
}

/// `spec` with its daemon run as `user`.
fn as_user(spec: DaemonSpec, user: User) -> DaemonSpec {
    match spec {
        DaemonSpec::Service(service) => {
            let mut fields = service.into_fields();
            fields.common.user = user;
            ServiceSpec::new(fields).map(DaemonSpec::from).unwrap()
        }
        DaemonSpec::Task(task) => {
            let mut fields = task.into_fields();
            fields.common.user = user;
            crate::spec::TaskSpec::new(fields).map(DaemonSpec::from).unwrap()
        }
    }
}

/// A refusal forgets the answer of the account it names, which is asked again, and no other's. One that names no
/// account forgets every answer: the account that refused cannot be told.
#[skuld::test]
fn a_refusal_forgets_the_answer_of_its_account_or_every_answer_when_it_names_none() {
    assert!(
        std::env::var_os("GOETIA_SERVICE_PASSWORD").is_none(),
        "this test needs GOETIA_SERVICE_PASSWORD unset"
    );
    let host = command(r"C:\app\app.exe");
    let (provider, _) = FakeProvider::new(host.clone(), host);
    let prompt = identity::Stated::answering(
        ["alice's", "bob's", "alice's again", "alice's third", "bob's again"]
            .into_iter()
            .map(|answer| Ok(answer.to_owned()))
            .collect(),
    );
    let mgr = Scm::with_shim(provider, CheckPermissions::Disable).with_password_prompt(prompt.clone());
    let id = Id::try_from("frpc").unwrap();
    let sid = |rid: u32| crate::backend::scm::sid::sid_from_parts(5, &[21, 1, 2, 3, rid]);
    let password = |account: &str, rid: u32| {
        mgr.password(&id, DaemonKind::Service, account, || Ok(sid(rid)))
            .unwrap()
    };
    let known = |password: &str| Answer::Known(password.to_owned());
    assert_eq!(password("alice", 1001), Answer::Asked);
    assert_eq!(password("bob", 1002), Answer::Asked);

    mgr.forget_refused(|| Ok(Some(sid(1001))));

    assert_eq!(password("alice", 1001), Answer::Asked);
    assert_eq!(password("alice", 1001), known("alice's again"));
    assert_eq!(password("bob", 1002), known("bob's"));

    mgr.forget_refused(|| Ok(None));

    assert_eq!(password("alice", 1001), Answer::Asked);
    assert_eq!(password("bob", 1002), Answer::Asked);
    assert_eq!(*prompt.asked.lock().unwrap(), ["alice", "bob", "alice", "alice", "bob"]);
}

/// The account's server may not answer. That is a lookup that failed: the account is not known to be gone, and every
/// answer is forgotten. The test ends the lookup.
#[skuld::test]
fn a_refused_accounts_lookup_that_does_not_answer_has_failed() {
    let host = command(r"C:\app\app.exe");
    let (provider, _) = FakeProvider::new(host.clone(), host);
    let prompt = identity::Stated::answering(vec![Ok("first".to_owned()), Ok("second".to_owned())]);
    let mgr = Scm::with_shim(provider, CheckPermissions::Disable).with_password_prompt(prompt.clone());
    let id = Id::try_from("frpc").unwrap();
    let password = || {
        let sid = crate::backend::scm::sid::sid_from_parts(5, &[21, 1, 2, 3, 1001]);
        mgr.password(&id, DaemonKind::Service, "alice", || Ok(sid)).unwrap()
    };
    assert_eq!(password(), Answer::Asked);
    let (release, held) = std::sync::mpsc::channel::<()>();
    let caller = std::thread::current().id();
    let soon = Budget::Bounded(Duration::from_millis(50)).start();

    let missing = mgr.logon_refused_over(soon, move || {
        // A lookup on the caller's own thread could only be waited for.
        if std::thread::current().id() != caller {
            _ = held.recv();
        }
        Err(Error::no_account(AccountKey::Name("alice".to_owned())))
    });

    assert_eq!(missing, None);
    assert_eq!(password(), Answer::Asked);
    drop(release);
}

/// With a prompt there to ask, an install of a daemon whose account needs no password reads nothing ahead and asks
/// nobody: LocalSystem, a built-in or a virtual account, as a `protocol: native` or a `protocol: plain` service, and a
/// task of a built-in.
#[skuld::test]
fn an_install_whose_account_needs_no_password_reads_nothing_ahead_and_asks_nobody() {
    assert!(
        std::env::var_os("GOETIA_SERVICE_PASSWORD").is_none(),
        "this test needs GOETIA_SERVICE_PASSWORD unset"
    );
    let host = command(r"C:\app\app.exe");
    let (provider, _) = FakeProvider::new(host.clone(), host);
    let mgr = Scm::with_shim(provider, CheckPermissions::Disable).with_password_prompt(NeverAsked);
    let native = daemon_spec(Restart::Never);
    let task = crate::backend::scm::test_support::task_spec(Some("30 3 * * *"));
    let mut specs = vec![native.clone(), simple_daemon(), task.clone()];
    for user in ["LocalService", r"NT AUTHORITY\NetworkService", r"NT SERVICE\frpc"] {
        specs.push(as_user(native.clone(), User::Name(user.to_owned())));
        specs.push(as_user(simple_daemon(), User::Name(user.to_owned())));
    }
    specs.push(as_user(task, User::Name("LocalService".to_owned())));

    for spec in &specs {
        let desired = mgr.render(spec).unwrap();
        mgr.ask_ahead(spec, &desired, || panic!("read ahead for {desired:?}"))
            .unwrap();
    }
}

/// A provided host that is the rendered one is accepted.
#[skuld::test]
fn a_provided_host_that_is_the_rendered_one_is_accepted() {
    let host = command(r"C:\app\host.exe");

    let accepted = confirm_provided(host.clone(), host.clone()).expect("the host agrees");

    assert_eq!(accepted, host);
}

/// A provided host that is not the rendered one is refused as a mismatch, whatever its cause (a
/// host that changed while the install waited, or a provider whose `preview` and `provide` disagree).
#[skuld::test]
fn a_provided_host_that_is_not_the_rendered_one_is_a_mismatch() {
    let (rendered, provided) = (command(r"C:\app\old.exe"), command(r"C:\app\new.exe"));

    let Err(Error::ShimHostMismatch {
        rendered: said,
        provided: gave,
    }) = confirm_provided(rendered.clone(), provided.clone())
    else {
        panic!("a provided host that is not the rendered one must be a mismatch");
    };

    assert_eq!((*said, *gave), (rendered, provided));
}

/// A registered host is the shim by its file name alone, quoted or not, with or without arguments.
#[skuld::test]
fn a_registered_host_is_a_shim_by_its_file_name() {
    let shim = format!(r"C:\Program Files\Goetia\goetia-shim-{SHIM_HEX}.exe");

    assert_eq!(
        shim_host(&format!(r#""{shim}" --service-host"#)),
        Some(PathBuf::from(&shim))
    );
    assert_eq!(shim_host(r"C:\bin\frpc.exe"), None);
    assert_eq!(
        shim_host(&format!(
            r"C:\Program Files\Goetia\goetia-shim-{SHIM_HEX}.k3j9.stale.exe"
        )),
        None,
        "a file set aside is not a service's host"
    );
}

/// An image that is read by nobody: the blob decides, and asking for the image is a bug.
fn no_image() -> Option<String> {
    panic!("a blob that decodes decides; the image is not read")
}

/// A decodable blob decides whether a service runs a shim, whatever its image is called: a
/// `StandaloneShim` host is not named `goetia-shim-<hex>.exe`, and a `protocol: native` service may be
/// registered over one. It has no decode error to carry.
#[skuld::test]
fn a_decodable_blob_decides_whether_a_service_runs_a_shim() {
    for (kind, answer) in [(Protocol::Plain, ShimKind::Shim), (Protocol::Native, ShimKind::NotShim)] {
        let said = shim_answer(Ok(&blob_of(kind)), no_image);
        assert_eq!(said.kind, answer, "{kind:?}");
        assert!(said.blob_error.is_none(), "{kind:?}");
    }
}

/// A blob that will not decode leaves the image's file name to decide: a shim host's name makes it a shim. Any other exe
/// is unknown, since a `StandaloneShim` host can have any name, and so is an image that could not be read. Each answer carries the
/// decode error, so that no caller can drop it.
#[skuld::test]
fn an_undecodable_blob_leaves_the_registered_image_to_decide_and_travels_with_the_answer() {
    let shim = format!(r#""C:\Program Files\Goetia\goetia-shim-{SHIM_HEX}.exe" --service-host"#);
    let corrupt = Arc::new(Error::blob("corrupt"));
    let image = |image: Option<&str>| image.map(str::to_string);

    for (registered, answer) in [
        (Some(shim.as_str()), ShimKind::Shim),
        (Some(r"C:\bin\frpc.exe"), ShimKind::Unknown),
        (None, ShimKind::Unknown),
    ] {
        let said = shim_answer(Err(&corrupt), || image(registered));
        assert_eq!(said.kind, answer, "{registered:?}");
        assert!(
            matches!(said.blob_error.as_deref(), Some(Error::Blob { message, .. }) if message == "corrupt"),
            "{registered:?}"
        );
    }
}

/// `stop` and `uninstall` judge the incomplete-stop record for a shim and for an unknown answer.
#[skuld::test]
fn only_a_service_known_not_to_run_a_shim_is_left_unjudged() {
    let said = |kind| ShimAnswer { kind, blob_error: None };

    assert!(said(ShimKind::Shim).judges_stop_record());
    assert!(said(ShimKind::Unknown).judges_stop_record());
    assert!(!said(ShimKind::NotShim).judges_stop_record());
}

/// Only a service that is gone refuses the read of its host as a matter of
/// course; any other failure is not "no shim", and is reported.
#[skuld::test]
fn only_a_gone_service_is_an_expected_refusal_to_read_its_host() {
    let os = |code: u32| Error::os("query configuration", std::io::Error::from_raw_os_error(code as i32));

    assert!(is_gone(&Error::NotInstalled { id: "x".to_string() }));
    assert!(is_gone(&os(ERROR_SERVICE_DOES_NOT_EXIST)));
    assert!(!is_gone(&os(ERROR_ACCESS_DENIED)));
}

/// The provider's folder, as an uninstall tells it: none without a provider, and unknown (with the
/// failure) for a provider whose `folder()` fails, which is not the absence of one.
#[skuld::test]
fn the_providers_folder_is_none_or_unknown() {
    let (folder, failed) = Scm::new().provider_folder();
    assert_eq!((folder, failed.is_none()), (ProviderFolder::None, true));

    let relative = Scm::with_shim(
        crate::shim::EmbeddedStockShim::new(None, Some(PathBuf::from("app"))),
        CheckPermissions::Disable,
    );
    let (folder, failed) = relative.provider_folder();
    assert_eq!(folder, ProviderFolder::Unknown);
    assert!(
        matches!(&failed, Some(Error::Step { source, .. }) if matches!(**source, Error::ShimPathRelative { .. })),
        "{failed:?}"
    );
}

/// A provider that sweeps nothing has no folder, whatever its host's path is: not the host's folder,
/// and no failure for a host with none or a relative one.
#[skuld::test]
fn a_standalone_provider_has_no_folder() {
    for exe in [r"C:\app\host.exe", "host.exe", r"C:\"] {
        let standalone = Scm::with_shim(
            crate::shim::StandaloneShim::new(PathBuf::from(exe), vec![]),
            CheckPermissions::Disable,
        );
        let (folder, failed) = standalone.provider_folder();
        assert_eq!((folder, failed.is_none()), (ProviderFolder::None, true), "{exe}");
    }
}

/// An uninstall of a standalone host whose cleanup fails promises no retry: there is no folder of its
/// provider for `uninstall` of an id that is no longer installed to sweep.
#[skuld::test]
fn a_failed_cleanup_of_a_standalone_host_promises_no_retry() {
    let id = Id::try_from("frpc").unwrap();
    let standalone = Scm::with_shim(
        crate::shim::StandaloneShim::new(PathBuf::from(r"C:\app\host.exe"), vec![]),
        CheckPermissions::Disable,
    );
    let (provider, unknown) = standalone.provider_folder();
    let failure = SweepFailure {
        error: Box::new(Error::os("list the running processes", std::io::Error::other("failed"))),
        not_deleted: vec![],
    };

    let said = finished_cleanup(&id, &provider, None, unknown, false, vec![failure])
        .expect_err("the cleanup failed")
        .report()
        .to_string();

    assert_eq!(
        said,
        "`frpc` was deleted, but the shim files it used were not cleaned up. Nothing is retried, since no shim provider \
         of this program sweeps a folder: failed to list the running processes: failed"
    );
}

/// A provider that cannot `preview` (its shim is not embedded) still has a folder, which an uninstall
/// names without reading the shim.
#[skuld::test]
fn the_providers_folder_does_not_need_its_preview() {
    use crate::shim::EmbeddedStockShim;

    let given = Scm::with_shim(
        EmbeddedStockShim::new(None, Some(PathBuf::from(r"C:\app"))),
        CheckPermissions::Disable,
    );
    assert!(matches!(
        given.provider().unwrap().preview(),
        Err(Error::ShimNotEmbedded)
    ));
    let (folder, failed) = given.provider_folder();
    assert_eq!(
        (folder, failed.is_none()),
        (ProviderFolder::At(PathBuf::from(r"C:\app")), true)
    );

    let default = Scm::with_shim(EmbeddedStockShim::new(None, None), CheckPermissions::Disable);
    let (folder, failed) = default.provider_folder();
    assert_eq!(
        (folder, failed.is_none()),
        (ProviderFolder::At(normalise(&folder_in(None).unwrap())), true)
    );
}

/// What an uninstall makes of the failures of its cleanup and of a provider folder that could not be
/// named: the provider's sweep does not depend on it, so it is no failure of its own, and is told only
/// beside one that is.
#[skuld::test]
fn an_unnamed_provider_folder_is_no_failed_cleanup_and_is_context_for_one() {
    let id = Id::try_from("frpc").unwrap();
    let unknown = || {
        Some(Error::Step {
            what: "the folder of this program's shim provider could not be determined".to_string(),
            hints: Vec::new(),
            source: Box::new(Error::ShimPathRelative {
                path: PathBuf::from("host.exe"),
            }),
        })
    };

    finished_cleanup(&id, &ProviderFolder::Unknown, None, unknown(), false, vec![])
        .expect("every sweep succeeded, so the folder is not an error");

    let file = PathBuf::from(r"C:\app\goetia-shim.exe");
    let failure = SweepFailure {
        error: Box::new(Error::os_at(
            "delete",
            &file,
            std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32),
        )),
        not_deleted: vec![file],
    };
    let said = finished_cleanup(&id, &ProviderFolder::Unknown, None, unknown(), false, vec![failure])
        .expect_err("a file could not be deleted")
        .report()
        .to_string();
    assert!(said.contains("could not be removed"), "{said}");
    assert!(said.contains("could not be determined"), "{said}");
}

/// A stock provider whose folder cannot be determined fails its sweep on the same cause: the cleanup
/// reports that once, and promises no retry, which would fail again.
#[skuld::test]
fn a_provider_whose_folder_and_sweep_fail_alike_is_reported_once_with_no_retry() {
    use crate::shim::EmbeddedStockShim;

    let id = Id::try_from("frpc").unwrap();
    let scm = Scm::with_shim(
        EmbeddedStockShim::new(Some(b"abc"), Some(PathBuf::from("app"))),
        CheckPermissions::Disable,
    );
    let (provider, unknown) = scm.provider_folder();
    assert_eq!(provider, ProviderFolder::Unknown);
    let swept = scm
        .provider()
        .unwrap()
        .sweep(&[], &scm.folders)
        .expect_err("a relative dir cannot be swept");

    let said = finished_cleanup(&id, &provider, None, unknown, true, vec![swept])
        .expect_err("the sweep failed")
        .report()
        .to_string();

    assert!(!said.contains("again to retry"), "{said}");
    assert_eq!(said.matches("which is not an absolute path").count(), 1, "{said}");
    assert!(!said.contains("could not be determined"), "{said}");
}

/// A `stop` whose process could not be held says so in the error that follows, led by it, and the
/// error under it keeps its class: a timeout is still indeterminate.
#[skuld::test]
fn a_stop_error_says_when_the_process_could_not_be_waited_for() {
    let id = Id::try_from("frpc").unwrap();
    let timeout = budget::timed_out("frpc", "stopped", Budget::Bounded(std::time::Duration::from_secs(1)));
    let error = unwaited(&id, std::io::Error::other("access denied"), timeout);

    assert!(error.is_indeterminate(), "{error:?}");
    let said = error.report().to_string();
    assert!(
        said.contains("`frpc`'s process") && said.contains("access denied"),
        "{said}"
    );
    assert!(said.contains("`frpc` did not report stopped within 1s"), "{said}");
}

/// The words of a `stop` whose process could not be held, and the failure to hold it, which is a
/// cause the one search reaches.
#[skuld::test]
fn a_stop_that_could_not_open_its_process_says_so_and_the_open_failure_is_searched() {
    use crate::error::error_tests::finds_os_code;

    let id = Id::try_from("frpc").unwrap();
    let timeout = || budget::timed_out("frpc", "stopped", Budget::Bounded(std::time::Duration::from_secs(1)));

    let said = unwaited(&id, std::io::Error::other("access denied"), timeout())
        .report()
        .to_string();
    assert_eq!(
        said,
        format!(
            "goetia could not hold `frpc`'s process (access denied), so it could not wait for the process to exit: {}",
            timeout().report()
        )
    );

    let error = unwaited(&id, std::io::Error::from_raw_os_error(5), timeout());
    assert!(finds_os_code(&error, 5), "{error:?}");
}

/// Every refusal `render_for_install` makes comes before the lock is taken and before the provider
/// writes: a refused install leaves no file behind. The install flow renders before it begins, and
/// `begin_install` renders nothing.
#[skuld::test]
fn a_refused_simple_install_never_reaches_the_provider() {
    let refused = [
        (
            "restart: always",
            ServiceFields {
                restart: Restart::Always,
                ..simple_fields()
            },
            command(r"C:\app\app.exe"),
        ),
        (
            "an account that does not resolve",
            ServiceFields {
                common: DaemonFields {
                    user: User::Id(AccountId::Uid(1000)),
                    ..simple_fields().common
                },
                ..simple_fields()
            },
            command(r"C:\app\app.exe"),
        ),
        (
            "a host path the registration writer would mangle",
            simple_fields(),
            command(r"C:\Program Files\Goetia\"),
        ),
    ];
    for (what, fields, host) in refused {
        let (provider, calls) = FakeProvider::new(host.clone(), host);
        let mgr = Scm::with_shim(provider, CheckPermissions::Disable);

        let err = mgr
            .install(&ServiceSpec::new(fields).map(DaemonSpec::from).unwrap(), false)
            .map(|_| ())
            .expect_err(what);

        assert!(
            matches!(err, Error::Invalid { .. } | Error::AccountLookup { .. }),
            "{what}: {err:?}"
        );
        let calls = calls.lock().unwrap();
        assert!(
            !calls.contains(&"provide") && !calls.contains(&"sweep"),
            "{what}: a refused install wrote through the provider: {calls:?}"
        );
    }
}

/// The id [`snapshot_with_config`] gives its daemon: a name no host installs a service under, so a regression
/// that reached `ScmSnapshot::service` would open it by name and fail with `NotInstalled` whatever the host
/// runs.
const SNAPSHOT_ID: &str = "goetia-unit-test-no-such-service";

/// The daemon `fields` describe, under [`SNAPSHOT_ID`], and a snapshot of it that has never opened a service,
/// with `config` already queried: any further SCM access would find no service of that name, so a test that
/// gets an answer shows there was none.
fn snapshot_with_config(mut fields: ServiceFields, command_line: &str) -> (DaemonSpec, ScmSnapshot) {
    fields.common.id = Id::try_from(SNAPSHOT_ID).unwrap();
    let spec = ServiceSpec::new(fields).map(DaemonSpec::from).unwrap();
    let blob = Blob {
        schema: crate::blob::SCHEMA,
        version: crate::version().to_string(),
        spec: spec.clone(),
    };
    let snapshot = ScmSnapshot::new(spec.common().id.clone(), Ok(blob), (Parameters::default(), None));
    let config = windows_service::service::ServiceConfig {
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::OnDemand,
        error_control: ServiceErrorControl::Normal,
        executable_path: PathBuf::from(command_line),
        load_order_group: None,
        tag_id: 0,
        dependencies: vec![],
        account_name: None,
        display_name: "frpc".into(),
    };
    assert!(snapshot.config.set(config).is_ok());
    (spec, snapshot)
}

#[skuld::test]
fn regenerate_keeps_the_installed_host_from_the_configuration_queried_once() {
    let (spec, snapshot) = snapshot_with_config(simple_fields(), r#""C:\Program Files\App\app.exe" --service-host"#);
    let (provider, calls) = FakeProvider::new(command(r"C:\elsewhere\host.exe"), command(r"C:\elsewhere\host.exe"));
    let mgr = Scm::with_shim(provider, CheckPermissions::Disable);

    let reg = mgr.service_regenerate(&spec, &snapshot).unwrap();

    assert_eq!(reg.executable, PathBuf::from(r"C:\Program Files\App\app.exe"));
    assert_eq!(reg.arguments, ["--service-host"]);
    assert_eq!(*calls.lock().unwrap(), Vec::<&str>::new(), "no provider is consulted");
}

/// A hold whose reads of SCM failed after a refused open reports both failures, behind what the
/// hold was for.
#[skuld::test]
fn a_failed_hold_reports_the_read_and_the_refused_open_it_followed() {
    let read = std::io::Error::from_raw_os_error(1722);
    let open = std::io::Error::from_raw_os_error(5);
    let (read_text, open_text) = (read.to_string(), open.to_string());
    let e = crate::error::unread_after_open_refused(100, open, read);

    let error = hold_failed(&Id::try_from("frpc").unwrap(), e);

    assert_eq!(error.raw_os_error(), Some(1722));
    assert_eq!(
        error.report().to_string(),
        format!(
            "failed to hold `frpc`'s process to wait for its exit: the process (pid 100) could not be opened \
             ({open_text}), and the re-read of what runs the daemon failed: {read_text}"
        )
    );
}

/// A hold whose read of SCM failed with a goetia error that left the outcome open is that error: the
/// CLI exits `4`, not `1`.
#[skuld::test]
fn a_failed_hold_keeps_the_class_of_the_goetia_error_the_read_carried() {
    let read = Error::Undetermined {
        id: "frpc".to_string(),
        reason: Box::new(Error::os("read", std::io::Error::other("SCM did not answer"))),
        recovery: "re-run".into(),
    };

    let error = hold_failed(&Id::try_from("frpc").unwrap(), std::io::Error::other(read));

    assert!(error.is_indeterminate(), "{error:?}");
    assert!(matches!(error.cause(), Error::Undetermined { .. }), "{error:?}");
}

/// A stop whose hold expired and whose STOP was sent is the wait that ran out, led by the process SCM
/// still named.
#[skuld::test]
fn an_unconfirmed_stop_names_the_process_scm_still_named_and_is_a_wait_timeout() {
    let budget = Budget::Bounded(std::time::Duration::from_secs(5));

    let error = unconfirmed_stop(&Id::try_from("frpc").unwrap(), 4242, budget);

    assert_eq!(
        error.report().to_string(),
        "SCM still named process 4242, which was gone, when the time ran out, so goetia cannot confirm that the process \
         of `frpc` exited: `frpc` did not report stopped within 5s. The request was not cancelled, so it may still get there. \
         Run `goetia daemon status frpc` to see its state. Wait longer with `--timeout <duration>` or `--no-timeout`"
    );
    assert!(error.is_indeterminate());
}

// uninstall's failures ================================================================================================

/// What each state of a failed uninstall says it left, and the hints, over a cause that is the same in all: a state
/// claims only what holds in it.
/// - An untouched service is not said to be stopped or disabled, and a failed `ChangeServiceConfig` is not documented to
///   change nothing.
/// - A retry reads the `disabled` an earlier `uninstall` left, which is not the original type.
/// - `goetia daemon kill` is named only where the service may not have stopped, and never for a failed hold, which is
///   goetia's own failure.
/// - `sc.exe stop` of a service already stopping is refused.
/// - Another `uninstall` is not advised over a daemon that may still run: it fails the same way.
#[skuld::test]
fn a_failed_uninstall_says_what_it_left_and_what_to_do() {
    use ServiceStartType::{AutoStart, BootStart, Disabled, OnDemand, SystemStart};

    let again = "Run `goetia daemon uninstall frpc` again";
    let kill = "If the service does not accept STOP, run `goetia daemon kill frpc`";
    let disabled = "`frpc` was not deleted and is now disabled, so `goetia daemon start frpc` fails";
    let marked = |goes: &str| {
        format!(
            "`frpc` was already marked for deletion, so `uninstall` did not disable or delete it. It is \
             removed once {goes}"
        )
    };
    let no_hold = "The service's process could not be held to wait for its exit";
    let keep = |command: &str| format!("To keep the service, run `{command}` to set its start type again");
    let enable = keep("goetia daemon enable frpc");
    let was = |previous| Undeleted::Disabled { previous };
    let hold = |service, stop| UninstallFailure::HoldFailed { service, stop };

    let mut rows = vec![
        (
            UninstallFailure::Untouched,
            "`frpc` was not deleted and nothing about it was changed".to_string(),
            vec![again.to_string()],
        ),
        (
            UninstallFailure::DisableFailed,
            "`frpc` was not deleted, and its start type may have changed".to_string(),
            vec![again.to_string()],
        ),
        (
            UninstallFailure::Stop(was(None)),
            disabled.to_string(),
            vec![again.to_string(), format!("{kill} first")],
        ),
        (
            UninstallFailure::Delete {
                previous: Some(AutoStart),
            },
            "`frpc` is stopped and disabled, but was not deleted. Its start type was automatic".to_string(),
            vec![again.to_string(), enable.clone()],
        ),
        (
            UninstallFailure::Delete { previous: None },
            "`frpc` is stopped and disabled, but was not deleted".to_string(),
            vec![again.to_string()],
        ),
        (
            UninstallFailure::Stop(Undeleted::MarkedBefore),
            marked("it stops and its last handle closes"),
            vec![kill.to_string()],
        ),
        (
            hold(was(Some(AutoStart)), StopSent::None),
            format!("{disabled}. Its start type was automatic. No STOP was sent. {no_hold}"),
            vec![
                format!("{again}. If it fails the same way, run `sc.exe stop frpc` first"),
                enable.clone(),
            ],
        ),
        (
            hold(was(None), StopSent::UnderWay),
            format!("{disabled}. The service was already stopping, so no STOP was sent. {no_hold}"),
            vec!["Wait until the service has stopped, then run `goetia daemon uninstall frpc` again".to_string()],
        ),
        (
            hold(Undeleted::MarkedBefore, StopSent::Maybe),
            format!(
                "{}. A STOP was sent and refused, and may have been delivered. None was sent after it. {no_hold}",
                marked("it stops and its last handle closes")
            ),
            vec![format!(
                "{again}. If it fails the same way, run `sc.exe stop frpc` first"
            )],
        ),
        (
            UninstallFailure::DaemonMayRun(was(Some(AutoStart))),
            format!(
                "{disabled}. Its start type was automatic. `uninstall` without `--no-stop` fails the same way while SCM \
                 holds the record of this stop"
            ),
            vec![
                "To remove the service and leave whatever still runs, run `goetia daemon uninstall --no-stop frpc`"
                    .to_string(),
                enable.clone(),
            ],
        ),
        (
            UninstallFailure::DaemonMayRun(Undeleted::MarkedBefore),
            marked("its last handle closes"),
            Vec::new(),
        ),
    ];
    for (previous, told, restore) in [
        (AutoStart, "Its start type was automatic", enable.clone()),
        (
            OnDemand,
            "Its start type was manual",
            keep("goetia daemon disable frpc"),
        ),
        (
            SystemStart,
            "Its start type was system",
            keep("sc.exe config frpc start= system"),
        ),
        (
            BootStart,
            "Its start type was boot",
            keep("sc.exe config frpc start= boot"),
        ),
        (
            Disabled,
            "Its original start type is unknown, because an earlier `uninstall` probably disabled it",
            "To keep the service, run `goetia daemon enable frpc` or `goetia daemon disable frpc` to set a start type"
                .to_string(),
        ),
    ] {
        rows.push((
            UninstallFailure::Stop(was(Some(previous))),
            format!("{disabled}. {told}"),
            vec![again.to_string(), format!("{kill} first"), restore],
        ));
    }

    for (state, text, hints) in rows {
        let cause = Error::os("stop `frpc`", std::io::Error::other("no answer"));
        let error = uninstall_failed(&Id::try_from("frpc").unwrap(), RunInFlight::Stop, &state, cause);
        let hints: String = hints.iter().map(|hint| format!(". {hint}")).collect();
        assert_eq!(
            error.report().to_string(),
            format!("{text}: failed to stop `frpc`: no answer{hints}")
        );
    }
}

/// The retry of a failed `--no-stop` uninstall keeps the flag, or it would stop the run it was asked to leave. One whose
/// service was not deleted under a run does not say that the service has stopped, and does not name `kill`.
#[skuld::test]
fn a_failed_no_stop_uninstall_is_retried_with_no_stop() {
    let again = "Run `goetia daemon uninstall --no-stop frpc` again";
    let enable = "To keep the service, run `goetia daemon enable frpc` to set its start type again";
    let disabled = "`frpc` was not deleted and is now disabled, so `goetia daemon start frpc` fails";
    let marked = "`frpc` was already marked for deletion, so `uninstall` did not disable or delete it. It is removed \
                  once it stops and its last handle closes";
    let rows = [
        (
            UninstallFailure::Untouched,
            "`frpc` was not deleted and nothing about it was changed".to_string(),
            vec![again],
        ),
        (
            UninstallFailure::DisableFailed,
            "`frpc` was not deleted, and its start type may have changed".to_string(),
            vec![again],
        ),
        (
            UninstallFailure::RunLeft(Undeleted::Disabled {
                previous: Some(ServiceStartType::AutoStart),
            }),
            format!("{disabled}. Its start type was automatic"),
            vec![again, enable],
        ),
        (
            UninstallFailure::RunLeft(Undeleted::MarkedBefore),
            marked.to_string(),
            vec![again],
        ),
    ];
    for (state, text, hints) in rows {
        let cause = Error::os("query `frpc`", std::io::Error::other("no answer"));
        let error = uninstall_failed(&Id::try_from("frpc").unwrap(), RunInFlight::Leave, &state, cause);
        let hints: String = hints.iter().map(|hint| format!(". {hint}")).collect();
        assert_eq!(
            error.report().to_string(),
            format!("{text}: failed to query `frpc`: no answer{hints}")
        );
    }
}

/// A failed delete says that the service has stopped only when it has.
#[skuld::test]
fn a_failed_delete_says_that_the_service_stopped_only_if_it_did() {
    let stopped = Uninstalled::Deleted {
        process: HoldOutcome::<u32>::NoProcess,
    };
    for (uninstalled, text) in [
        (stopped, "`frpc` is stopped and disabled, but was not deleted"),
        (
            Uninstalled::Left,
            "`frpc` was not deleted and is now disabled, so `goetia daemon start frpc` fails",
        ),
    ] {
        let cause = Error::os("delete service `frpc`", std::io::Error::other("no answer"));

        let error = uninstall_failed(
            &Id::try_from("frpc").unwrap(),
            RunInFlight::Leave,
            &uninstalled.not_deleted(None),
            cause,
        );

        assert_eq!(
            error.report().to_string(),
            format!(
                "{text}: failed to delete service `frpc`: no answer. Run `goetia daemon uninstall --no-stop frpc` again"
            )
        );
    }
}

#[skuld::test]
fn is_not_found_io_matches_the_actor_open_error_for_a_gone_service() {
    assert!(is_not_found_io(&std::io::Error::from_raw_os_error(1060)));
    assert!(!is_not_found_io(&std::io::Error::from_raw_os_error(5)));
}

#[skuld::test]
fn a_denied_service_manager_open_is_named_as_the_managers() {
    let denied = std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32);
    let report = open_refused(
        "uninstall",
        "the service manager",
        "open the Service Control Manager to uninstall `x`",
        denied,
    )
    .report()
    .to_string();
    assert!(
        report.contains("`uninstall` was denied access to the service manager"),
        "{report}"
    );
    assert!(!report.contains("to service"), "{report}");
}

// What an uninstall decides before the stop and after the delete ------------------------------------------------------

/// `plan_uninstall` over `blob` and an image that reads as `image`. `asked` gets what is asked for, in order:
/// `"lock"`, by the plan or later by its sweep, and `"image"`.
fn planned<'a>(
    asked: &'a std::sync::Mutex<Vec<&'static str>>,
    blob: std::result::Result<&Blob, &Arc<Error>>,
    in_flight: RunInFlight,
    image: impl Fn() -> Result<String>,
) -> UninstallPlan<'a, ()> {
    plan_uninstall(
        blob,
        in_flight,
        || {
            asked.lock().unwrap().push("lock");
            Ok(())
        },
        || {
            asked.lock().unwrap().push("image");
            image()
        },
    )
    .expect("the lock is given")
}

fn shim_image() -> Result<String> {
    Ok(format!(
        r#""C:\Program Files\Goetia\goetia-shim-{SHIM_HEX}.exe" --service-host"#
    ))
}

/// The install lock comes before the first read of the service's image, so that no read is one an
/// install in progress is about to change: for a blob that may run a shim (`protocol: plain`, or one that
/// would not decode), and a `protocol: native` service takes neither.
#[skuld::test]
fn an_uninstall_takes_the_install_lock_before_it_reads_the_image() {
    let corrupt = Arc::new(Error::blob("corrupt"));
    for (what, blob) in [("simple", Ok(blob_of(Protocol::Plain))), ("undecodable", Err(corrupt))] {
        let asked = std::sync::Mutex::default();
        let plan = planned(&asked, blob.as_ref(), RunInFlight::Stop, shim_image);

        let asked = asked.lock().unwrap();
        assert!(matches!(plan.lock, SweepLock::Held(())), "{what}");
        assert_eq!(asked.first(), Some(&"lock"), "{what}: {asked:?}");
        assert!(asked.contains(&"image"), "{what}: the host is read: {asked:?}");
    }

    let asked = std::sync::Mutex::default();
    let plan = planned(&asked, Ok(&blob_of(Protocol::Native)), RunInFlight::Stop, shim_image);

    assert!(matches!(plan.lock, SweepLock::Unneeded));
    let asked = asked.lock().unwrap();
    assert!(
        asked.is_empty(),
        "a managed service has no lock and no image read: {asked:?}"
    );
}

/// `--no-stop` takes no lock before the delete: another `uninstall` can hold it while it waits for the very run that
/// this one is called from. For a service that had stopped it takes the lock before it reads what the sweep must keep.
/// For a run that is left it never does.
#[skuld::test]
fn a_no_stop_uninstall_takes_the_install_lock_only_for_its_sweep() {
    let corrupt = Arc::new(Error::blob("corrupt"));
    let id = Id::try_from("frpc").unwrap();
    for (what, blob) in [("plain", Ok(blob_of(Protocol::Plain))), ("undecodable", Err(corrupt))] {
        for stopped in [true, false] {
            let cell = format!("{what}, stopped {stopped}");
            let (provider, calls) = FakeProvider::new(command(r"C:\app\app.exe"), command(r"C:\app\app.exe"));
            // The first read of what the sweep must keep. It fails, so that the test reads nothing of this machine.
            let tasks = crate::backend::scm::manager::task::fake::Fake::new();
            if stopped {
                let read = Arc::clone(&calls);
                tasks
                    .on_names(Err(Error::os("list the tasks", std::io::Error::other("stopped"))))
                    .during(move || read.lock().unwrap().push("references"));
            }
            let scm = Scm::with_shim(provider, CheckPermissions::Disable).with_tasks(Box::new(tasks.clone()));

            let plan = planned(&calls, blob.as_ref(), RunInFlight::Leave, shim_image);

            let planned = calls.lock().unwrap().clone();
            assert!(!planned.contains(&"lock"), "{cell}: {planned:?}");
            assert!(matches!(plan.host, Ok(Some(_))), "{cell}: the host is read");
            calls.lock().unwrap().clear();
            let uninstalled = if stopped {
                Uninstalled::Deleted {
                    process: HoldOutcome::NoProcess,
                }
            } else {
                Uninstalled::Left
            };

            let cleaned = scm.after_uninstall(&id, uninstalled, plan.host, plan.lock);

            assert_eq!(cleaned.is_err(), stopped, "{cell}: {cleaned:?}");
            let expected: &[&str] = if stopped { &["lock", "references"] } else { &[] };
            assert_eq!(*calls.lock().unwrap(), expected, "{cell}");
            tasks.finish();
        }
    }
}

/// A lock that records its taking as `"lock"` and its release as `"unlock"`.
struct Held<'a>(&'a std::cell::RefCell<Vec<&'static str>>);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().push("unlock");
    }
}

/// A hosted install's steps up to its scope, in the order [`hosted_scope`] takes them, with the step named by
/// `fails` failing the nth time it is taken. Returns what was done, in order, including the release of the lock it
/// returns.
fn hosted_steps(fails: Option<(&'static str, usize)>) -> (Vec<&'static str>, bool) {
    let done = std::cell::RefCell::new(vec![]);
    let step = |name: &'static str| {
        done.borrow_mut().push(name);
        let nth = done.borrow().iter().filter(|done| **done == name).count();
        match fails == Some((name, nth)) {
            true => Err(Error::os(name, std::io::Error::other("failed"))),
            false => Ok(()),
        }
    };
    let scope = hosted_scope(
        || {
            step("lock")?;
            Ok(Held(&done))
        },
        || step("folders"),
        || step("refuse"),
        || step("ask"),
        || step("provide"),
    );
    let ok = scope.is_ok();
    drop(scope);
    (done.into_inner(), ok)
}

/// A hosted install never asks for the password under the install lock: goetia's folders are made under it and it
/// is let go before the refusals and the ask, then taken again for the rest of the install, which makes the folders
/// again, refuses again (what the refusals judge may have changed while a person typed) and provides the host under
/// it. A failed step ends the install with every lock let go.
#[skuld::test]
fn a_hosted_install_asks_outside_the_install_lock() {
    for (fails, done) in [
        (
            None,
            &[
                "lock", "folders", "unlock", "refuse", "ask", "lock", "folders", "refuse", "provide", "unlock",
            ][..],
        ),
        (Some(("folders", 1)), &["lock", "folders", "unlock"]),
        (Some(("refuse", 1)), &["lock", "folders", "unlock", "refuse"]),
        (Some(("ask", 1)), &["lock", "folders", "unlock", "refuse", "ask"]),
        (
            Some(("folders", 2)),
            &[
                "lock", "folders", "unlock", "refuse", "ask", "lock", "folders", "unlock",
            ],
        ),
        (
            Some(("refuse", 2)),
            &[
                "lock", "folders", "unlock", "refuse", "ask", "lock", "folders", "refuse", "unlock",
            ],
        ),
        (
            Some(("provide", 1)),
            &[
                "lock", "folders", "unlock", "refuse", "ask", "lock", "folders", "refuse", "provide", "unlock",
            ],
        ),
    ] {
        assert_eq!(hosted_steps(fails), (done.to_vec(), fails.is_none()), "{fails:?} fails");
    }
}

/// With nobody to ask, an install that would write a real user's daemon is refused ahead of its lock, naming why nobody
/// was asked; one that would write nothing needs no password.
#[skuld::test]
fn a_manager_with_nobody_to_ask_refuses_an_install_that_writes_ahead_of_its_lock() {
    assert!(
        std::env::var_os("GOETIA_SERVICE_PASSWORD").is_none(),
        "this test needs GOETIA_SERVICE_PASSWORD unset"
    );
    let name = own_account();
    identity::require_user_account(&name, None).expect("precondition: this test runs as a user");
    let task = crate::backend::scm::test_support::task_spec_as(User::Name(name.clone()), None);
    let desired = WindowsDefinition::Task(
        crate::backend::scm::task_xml::TaskXml::new(&task, crate::backend::scm::test_support::task_host()).unwrap(),
    );
    for absence in [
        PromptAbsence::NoPrompt,
        PromptAbsence::Declined,
        PromptAbsence::NoConsole,
        PromptAbsence::StderrRedirected,
        PromptAbsence::NoConsoleAndStderrRedirected,
        PromptAbsence::NoConsoleWindow,
        PromptAbsence::DeclinedWithoutConsole,
    ] {
        let mgr = Scm::new().without_password_prompt(absence);

        mgr.ask_ahead(&task, &desired, || Ok(false)).unwrap();
        let refused = mgr.ask_ahead(&task, &desired, || Ok(true)).expect_err("no password");

        assert!(
            matches!(&refused, Error::PasswordRequired { account, kind: DaemonKind::Task, absence: a } if *account == name && *a == absence),
            "{refused:?}"
        );
    }
}

/// An install that takes no lock (a `protocol: native` service's) neither reads nor asks ahead of itself: its write asks,
/// with no lock held.
#[skuld::test]
fn an_install_that_takes_no_lock_leaves_the_ask_to_its_write() {
    assert!(
        std::env::var_os("GOETIA_SERVICE_PASSWORD").is_none(),
        "this test needs GOETIA_SERVICE_PASSWORD unset"
    );
    let prompt = identity::Stated::answering(vec![Ok("secret".to_owned())]);
    let mgr = Scm::new().with_password_prompt(prompt.clone());
    let mut reads = 0;
    let writes = || {
        reads += 1;
        Ok(true)
    };

    let scope = mgr
        .begin_install(
            &daemon_spec(Restart::Never),
            &service_of(Some(&own_account())),
            writes,
            &mut (),
        )
        .unwrap();

    assert!(scope.is_none(), "no lock is taken");
    assert_eq!(reads, 0);
    assert_eq!(*prompt.asked.lock().unwrap(), Vec::<String>::new());
}

/// A host that could not be read is not "no shim": it is reported, and no process is held for it. A
/// host that is not a shim file by name is neither held nor reported, and nothing of it is swept.
#[skuld::test]
fn an_uninstall_holds_the_process_of_a_shim_file_alone() {
    let blob = blob_of(Protocol::Plain);
    let unread = || -> Result<String> { Err(Error::os("query configuration", std::io::Error::other("denied"))) };
    let user_exe = || -> Result<String> { Ok(r"C:\bin\frpc.exe".to_string()) };

    let asked = std::sync::Mutex::default();
    let shim = planned(&asked, Ok(&blob), RunInFlight::Stop, shim_image);
    assert!(matches!(shim.host, Ok(Some(_))));
    assert!(shim.hold());

    for (what, image, unread) in [
        ("unread", &unread as &dyn Fn() -> Result<String>, true),
        ("not a shim file", &user_exe, false),
    ] {
        let plan = planned(&asked, Ok(&blob), RunInFlight::Stop, image);

        assert!(!plan.hold(), "{what}");
        assert_eq!(plan.host.is_err(), unread, "{what}");
        assert!(matches!(plan.host, Err(_) | Ok(None)), "{what}");
    }
}

/// A service that is gone refuses the read of its host as a matter of course,
/// and has no shim file to hold.
#[skuld::test]
fn a_host_that_is_gone_is_not_an_unread_one() {
    let gone = || -> Result<String> { Err(Error::NotInstalled { id: "frpc".to_string() }) };

    let asked = std::sync::Mutex::default();
    let plan = planned(&asked, Ok(&blob_of(Protocol::Plain)), RunInFlight::Stop, gone);

    assert!(matches!(plan.host, Ok(None)));
}

/// `finish_uninstall` is told nothing for a host that is not a shim file, and for one that could not
/// be read it reports that, and sweeps nothing.
#[skuld::test]
fn an_uninstall_reports_an_unread_host_and_sweeps_nothing_for_it() {
    let id = Id::try_from("frpc").unwrap();
    let unread = || Error::os("query configuration", std::io::Error::other("denied"));
    let deleted = || Uninstalled::Deleted {
        process: HoldOutcome::NoProcess,
    };
    let (provider, calls) = FakeProvider::new(command(r"C:\app\app.exe"), command(r"C:\app\app.exe"));
    let scm = Scm::with_shim(provider, CheckPermissions::Disable);

    scm.after_uninstall(&id, deleted(), Ok(None), no_lock()).unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        Vec::<&str>::new(),
        "a host that is not a shim file is swept"
    );

    let said = scm
        .after_uninstall(&id, deleted(), Err(unread()), no_lock())
        .expect_err("an unread host is reported")
        .report()
        .to_string();
    assert!(said.contains("host could not be read"), "{said}");
    assert!(said.contains("denied"), "{said}");
    assert_eq!(
        *calls.lock().unwrap(),
        Vec::<&str>::new(),
        "nothing is swept for an unread host"
    );

    scm.after_uninstall(&id, Uninstalled::Left, Err(unread()), no_lock())
        .unwrap();
}

/// The lock of an uninstall that has nothing to sweep.
fn no_lock() -> SweepLock<'static, ()> {
    SweepLock::AtSweep(Box::new(|| panic!("the install lock was taken with nothing to sweep")))
}

/// An uninstall that takes the install lock only for its sweep has deleted the service by then: a lock it cannot take is
/// told as a cleanup that failed, and nothing is swept. A service it left has nothing to sweep, and takes no lock.
#[skuld::test]
fn an_uninstall_that_cannot_take_the_lock_for_its_sweep_says_the_service_was_deleted() {
    let id = Id::try_from("frpc").unwrap();
    let host = || Ok(Some(PathBuf::from(format!(r"C:\app\goetia-shim-{SHIM_HEX}.exe"))));
    let (provider, calls) = FakeProvider::new(command(r"C:\app\app.exe"), command(r"C:\app\app.exe"));
    let scm = Scm::with_shim(provider, CheckPermissions::Disable);
    let deleted = Uninstalled::Deleted {
        process: HoldOutcome::NoProcess,
    };

    let denied = SweepLock::<()>::AtSweep(Box::new(|| {
        Err(Error::os("take the install lock", std::io::Error::other("denied")))
    }));

    let said = scm
        .after_uninstall(&id, deleted, host(), denied)
        .expect_err("the lock could not be taken")
        .report()
        .to_string();

    assert_eq!(
        said,
        "`frpc` was deleted, but the shim files it used were not cleaned up. Nothing is retried, since no shim provider \
         of this program sweeps a folder: failed to take the install lock: denied"
    );
    assert_eq!(*calls.lock().unwrap(), Vec::<&str>::new(), "nothing is swept");

    scm.after_uninstall(&id, Uninstalled::Left, host(), no_lock()).unwrap();
}

#[skuld::test]
fn a_command_line_with_a_nul_is_split_up_to_it() {
    assert_eq!(
        split_command_line("C:\\a.exe one\0 two"),
        (PathBuf::from(r"C:\a.exe"), vec!["one".to_string()])
    );
}

/// `CommandLineToArgvW` answers an empty string with the current executable.
#[skuld::test]
fn a_command_line_with_nothing_before_its_nul_has_no_executable() {
    for cmdline in ["", "\0C:\\a.exe", " \t \0C:\\a.exe", "  "] {
        assert_eq!(
            split_command_line(cmdline),
            (PathBuf::new(), Vec::new()),
            "{}",
            cmdline.escape_debug()
        );
    }
}

// Task Scheduler that cannot be read ==================================================================================

fn unusable_task_scheduler() -> crate::backend::scm::manager::task::fake::Fake {
    let fake = crate::backend::scm::manager::task::fake::Fake::new();
    fake.on_names(Err(Error::os(
        "list the tasks",
        std::io::Error::other("the Schedule service stopped"),
    )));
    fake
}

/// Only a service's install sets Task Scheduler's failure aside: a task's own install needs the store.
#[skuld::test]
fn only_a_services_install_reads_with_task_scheduler_unusable_set_aside() {
    assert_eq!(purpose_of(&simple_daemon()), Purpose::ServiceInstall);
    assert_eq!(purpose_of(&daemon_spec(Restart::Never)), Purpose::ServiceInstall);
    assert_eq!(
        purpose_of(&crate::testing::task(
            "nightly",
            vec![r"C:\bin\job.exe".to_string()],
            None
        )),
        Purpose::Verb
    );
}

/// What an install sweeps is files nothing references, and a Task Scheduler that cannot say what its tasks
/// run says nothing of that: the sweep is skipped, and the install goes on without it.
#[skuld::test]
fn install_ignores_a_failed_sweep() {
    let (provider, calls) = FakeProvider::new(command(r"C:\app\app.exe"), command(r"C:\app\app.exe"));
    let fake = unusable_task_scheduler();
    let scm = Scm::with_shim(provider, CheckPermissions::Disable).with_tasks(Box::new(fake.clone()));

    scm.sweep_before_install(scm.provider().unwrap());

    assert_eq!(
        *calls.lock().unwrap(),
        Vec::<&str>::new(),
        "nothing is swept when what is referenced is unknown"
    );
    fake.finish();
}

/// A stated limit: an uninstall cannot know which shim files a task references while Task Scheduler is
/// unusable, so it reports the file it left rather than sweep what a task may still run.
#[skuld::test]
fn a_service_uninstall_with_an_unusable_task_scheduler_reports_the_leftover_shim_file() {
    let id = Id::try_from("frpc").unwrap();
    let (provider, calls) = FakeProvider::new(command(r"C:\app\app.exe"), command(r"C:\app\app.exe"));
    let fake = unusable_task_scheduler();
    let scm = Scm::with_shim(provider, CheckPermissions::Disable).with_tasks(Box::new(fake.clone()));
    let host = PathBuf::from(format!(r"C:\app\goetia-shim-{SHIM_HEX}.exe"));

    let said = scm
        .finish_uninstall(&id, Ok(host), HoldOutcome::NoProcess, SweepLock::Held(()))
        .expect_err("the cleanup could not finish")
        .report()
        .to_string();

    assert!(
        said.contains("`frpc` was deleted, but the shim files it used were not cleaned up"),
        "{said}"
    );
    assert!(said.contains("the Schedule service stopped"), "{said}");
    assert_eq!(*calls.lock().unwrap(), Vec::<&str>::new(), "nothing was swept");
    fake.finish();
}

// the writes after the service ========================================================================================

/// The order of the writes after the service ([`writes_after_service`] says why): the marker first on a create, the
/// pre-shutdown time first on an update.
#[skuld::test]
fn a_create_writes_the_marker_before_the_preshutdown_time_and_an_update_after_it() {
    let time = Duration::from_secs(40);
    assert_eq!(
        writes_after_service(Some(time), true),
        [
            Write::Parameters,
            Write::Preshutdown(time),
            Write::Environment,
            Write::FailureActions
        ]
    );
    assert_eq!(
        writes_after_service(Some(time), false),
        [
            Write::Preshutdown(time),
            Write::Parameters,
            Write::Environment,
            Write::FailureActions
        ]
    );
    for create in [true, false] {
        assert_eq!(
            writes_after_service(None, create),
            [Write::Parameters, Write::Environment, Write::FailureActions],
            "no pre-shutdown time to write (create: {create})"
        );
    }
}

/// A snapshot of the service `frpc` with the blob a read left it: `Ok` for one that decoded, `Err` for one that did not.
fn snapshot_of(blob: Decoded) -> ScmSnapshot {
    ScmSnapshot::new(Id::try_from("frpc").unwrap(), blob, (Parameters::default(), None))
}

/// The pre-shutdown time of an installed service is read where goetia sets one, so that its drift shows, and not for a
/// native service, whose time is its own. A service whose blob does not decode is read: what it has is shown as it is.
#[skuld::test]
fn the_preshutdown_time_is_read_of_a_plain_service_and_of_one_whose_blob_does_not_decode() {
    let undecodable = snapshot_of(Err(Arc::new(Error::blob("corrupt"))));

    assert!(reads_preshutdown(&snapshot_of(Ok(blob_of(Protocol::Plain)))), "plain");
    assert!(
        !reads_preshutdown(&snapshot_of(Ok(blob_of(Protocol::Native)))),
        "native"
    );
    assert!(reads_preshutdown(&undecodable), "a blob that does not decode");
}

/// The service an install replaces counts as one whose time goetia set only when its blob says it was plain: with
/// none (a create) or a blob that does not decode it is not known to have been, and the value it has is left alone.
#[skuld::test]
fn a_service_is_known_to_have_had_its_preshutdown_time_set_only_by_a_blob_that_says_plain() {
    let undecodable = snapshot_of(Err(Arc::new(Error::blob("corrupt"))));

    assert!(
        preshutdown_was_set(Some(&snapshot_of(Ok(blob_of(Protocol::Plain))))),
        "plain"
    );
    assert!(
        !preshutdown_was_set(Some(&snapshot_of(Ok(blob_of(Protocol::Native))))),
        "native"
    );
    assert!(!preshutdown_was_set(Some(&undecodable)), "a blob that does not decode");
    assert!(!preshutdown_was_set(None), "a create");
}

// logon ===============================================================================================================

/// The service definition registered for `account`.
fn service_of(account: Option<&str>) -> WindowsDefinition {
    WindowsDefinition::Service(dummy_reg(account))
}

/// A service account is never asked a password for, nor given the variable's: LocalSystem, a built-in, a virtual
/// account.
#[skuld::test]
fn a_service_account_logs_on_without_a_password() {
    let mgr = Scm::new().with_password_prompt(NeverAsked);
    for account in [
        None,
        Some(r"NT AUTHORITY\LocalService"),
        Some(r"NT SERVICE\goetia-test"),
    ] {
        let logon = mgr.logon(&daemon_spec(Restart::Never), &service_of(account)).unwrap();
        let Answer::Known(Logon {
            account: DaemonAccount::Service(_),
            password: None,
        }) = logon
        else {
            panic!("{account:?} logs on with no password");
        };
    }
}

/// An account that is no user is refused before its password is asked for or required.
#[skuld::test]
fn an_account_that_is_no_user_is_refused_before_the_password() {
    for name in [r"\", r".\", "Administrators", "Users", "goetia-no-such-account-7f3a"] {
        assert!(
            generate::account_needs_password(Some(name)),
            "`{name}` needs a password"
        );
        for mgr in [Scm::new(), Scm::new().with_password_prompt(NeverAsked)] {
            let spec = as_user(daemon_spec(Restart::Never), User::Name(name.to_owned()));
            let Err(err) = mgr.logon(&spec, &service_of(Some(name))) else {
                panic!("`{name}` is no user");
            };
            assert!(matches!(err, Error::AccountLookup { .. }), "`{name}`: {err:?}");
            if name.contains("no-such-account") {
                let text = err.to_string();
                assert!(text.contains(&format!("user `{name}` was not found")), "{text}");
            }
        }
    }
}

/// The name of the account this test runs as.
fn own_account() -> String {
    identity::account_name_of_sid(&crate::elevation::test_support::process_user_sid())
        .expect("the account this test runs as has a name")
}

/// A user's password is asked for once, and the logon has it at the next try; with nobody to ask it is required.
#[skuld::test]
fn a_user_logs_on_with_the_password_a_person_gave_before() {
    assert!(
        std::env::var_os("GOETIA_SERVICE_PASSWORD").is_none(),
        "this test needs GOETIA_SERVICE_PASSWORD unset"
    );
    let name = own_account();
    let desired = service_of(Some(&name));
    let prompt = identity::Stated::answering(vec![Ok("secret".to_owned())]);
    let mgr = Scm::new().with_password_prompt(prompt.clone());
    let spec = daemon_spec(Restart::Never);

    assert!(matches!(mgr.logon(&spec, &desired).unwrap(), Answer::Asked));
    let Answer::Known(logon) = mgr.logon(&spec, &desired).unwrap() else {
        panic!("the password is known by now");
    };

    assert!(matches!(logon.account, DaemonAccount::User(_)));
    assert_eq!(logon.password.as_deref(), Some("secret"));
    assert_eq!(*prompt.asked.lock().unwrap(), [name.as_str()]);
    assert!(matches!(
        Scm::new().logon(&spec, &desired),
        Err(Error::PasswordRequired { .. })
    ));
}

/// Every write that asks a person writes nothing and wants the id read again: a create, an update and a change of
/// kind, of a service and of a task.
#[skuld::test]
fn a_write_that_asked_a_person_writes_nothing(#[fixture(scm_group)] _group: &Group) {
    use crate::backend::scm::test_support::{registered_task, task_host};

    /// Removes the daemon a broken write would leave.
    struct Removed(Id);
    impl Drop for Removed {
        fn drop(&mut self) {
            match ServiceManager::uninstall(&Scm::new(), &self.0, RunInFlight::Stop) {
                Ok(()) | Err(Error::NotInstalled { .. }) => {}
                Err(e) => eprintln!("warning: `{}` was not removed: {e}", self.0),
            }
        }
    }
    assert!(
        std::env::var_os("GOETIA_SERVICE_PASSWORD").is_none(),
        "this test needs GOETIA_SERVICE_PASSWORD unset"
    );
    const ID: &str = "goetia-test-asked-write";
    let id = Id::try_from(ID).unwrap();
    let _removed = Removed(id.clone());
    let name = own_account();
    let own = |spec| as_user(spec, User::Name(name.clone()));
    let service = own(ServiceSpec::new(base_fields(ID, vec![r"C:\bin\frpc.exe".to_string()]))
        .map(DaemonSpec::from)
        .unwrap());
    let task = own(crate::testing::task(
        ID,
        vec![r"C:\bin\job.exe".to_string()],
        Some("30 3 * * *"),
    ));
    let blob = |spec: &DaemonSpec| crate::blob::Blob {
        schema: crate::blob::SCHEMA,
        version: crate::version().to_string(),
        spec: spec.clone(),
    };
    let installed_service = || {
        WindowsSnapshot::Service(ScmSnapshot::new(
            id.clone(),
            Ok(blob(&service)),
            (Parameters::default(), None),
        ))
    };
    let installed_task = || {
        WindowsSnapshot::Task(TaskSnapshot::new(
            id.clone(),
            Ok(blob(&task)),
            registered_task(&task, true),
        ))
    };
    for (case, spec, snapshot) in [
        ("a service is created", &service, None),
        ("a service is updated", &service, Some(installed_service())),
        ("a task becomes a service", &service, Some(installed_task())),
        ("a task is created", &task, None),
        ("a task is updated", &task, Some(installed_task())),
        ("a service becomes a task", &task, Some(installed_service())),
    ] {
        let fake = crate::backend::scm::manager::task::fake::Fake::new();
        let prompt = identity::Stated::answering(vec![Ok("wrong".to_owned())]);
        let (provider, _) = FakeProvider::new(task_host(), task_host());
        let mgr = Scm::with_shim(provider, CheckPermissions::Disable)
            .with_tasks(Box::new(fake.clone()))
            .with_password_prompt(prompt.clone());
        let desired = mgr.render(spec).unwrap();
        let mut scope = None;

        let wrote = Backend::write(
            &mgr,
            spec,
            &desired,
            &Outcome::Create,
            snapshot.as_ref(),
            &mut scope,
            &mut (),
        )
        .unwrap();

        assert!(matches!(wrote, WriteOutcome::Raced), "{case}: {wrote:?}");
        assert_eq!(*prompt.asked.lock().unwrap(), [name.as_str()], "{case}");
        assert!(scope.is_none(), "{case}: the install lock is not taken");
        assert_eq!(fake.calls(), [], "{case}");
        assert!(matches!(marked::look(id.as_str()).unwrap(), Record::Absent), "{case}");
    }
}

/// `run` refuses a service before it asks for a run, so a service that reaches `begin_run` is a
/// mistake of the caller: it is not a task.
#[skuld::test]
fn begin_run_of_a_service_is_not_a_task() {
    let snapshot = ScmSnapshot::new(
        Id::try_from("frpc").unwrap(),
        Ok(blob_of(crate::spec::Protocol::Native)),
        (Parameters::default(), None),
    );

    match crate::backend::Backend::begin_run(&Scm::new(), WindowsSnapshot::Service(snapshot), &mut ()) {
        Err(Error::NotATask { id }) => assert_eq!(id, "frpc"),
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("a service began a run"),
    }
}

/// What the installed definition of a service shows as its account, for what SCM names (`live`) and the blob's user: the
/// blob's spelling while both name one account, by SID, and otherwise what SCM names. An account that cannot be looked
/// up is an error.
#[skuld::test]
fn a_services_shown_account_is_the_blobs_unless_scm_names_another() {
    use crate::backend::scm::sid::{sid_from_parts, system};
    use identity::Written;

    const ALICE: &str = "S-1-5-21-1-2-3-1001";
    const BOB: &str = "S-1-5-21-1-2-3-1002";
    const NOBODY: &str = "S-1-5-21-1-2-3-999999";
    let missing = || Error::no_account(AccountKey::Name("gone".to_owned()));
    let unanswered = || Error::os("look up", std::io::Error::other("no domain controller"));
    let by_id = |sid: &str| User::Id(AccountId::Sid(sid.to_owned()));
    // The name of the blob's account.
    let resolve = |user: &User| match user {
        User::Id(AccountId::Sid(sid)) => match sid.as_str() {
            ALICE => Ok(crate::backend::Identity {
                user: r"HOST\alice".to_owned(),
            }),
            BOB => Err(unanswered()),
            NOBODY => Err(missing()),
            _ => panic!("`{sid}` was resolved"),
        },
        _ => identity::resolve(user),
    };
    // The SID of an account: of the blob's by how its spec wrote it, of SCM's by the name alone.
    let lookup = |name: &str, written: Option<Written<'_>>| match (name, written) {
        (r".\alice", None)
        | ("alice", Some(Written::Name("alice")))
        | (r"HOST\alice", Some(Written::Name(r"HOST\alice") | Written::Sid(ALICE))) => {
            Ok(sid_from_parts(5, &[21, 1, 2, 3, 1001]))
        }
        (r".\carol", None) => Ok(sid_from_parts(5, &[21, 1, 2, 3, 1003])),
        ("LocalSystem", None) => Ok(system()),
        (r".\gone", None | Some(Written::Name(r".\gone"))) => Err(missing()),
        (r".\bob", None | Some(Written::Name(r".\bob"))) => Err(unanswered()),
        _ => panic!("`{name}`, written as {written:?}, was looked up"),
    };
    let named = |name: &str| User::Name(name.to_owned());
    let id = Id::try_from("frpc").unwrap();
    // (what SCM names, the blob's user, what is shown)
    for (live, user, shown) in [
        (Some(r".\alice"), named(r"HOST\alice"), Some(r"HOST\alice")),
        (Some(r".\alice"), named("alice"), Some("alice")),
        (Some(r".\alice"), by_id(ALICE), Some(r"HOST\alice")),
        (Some(r".\carol"), named("alice"), Some(r".\carol")),
        (Some(r".\carol"), by_id(ALICE), Some(r".\carol")),
        (Some(r".\alice"), User::Root, Some(r".\alice")),
        (None, named("alice"), None),
        (Some(r".\gone"), named("alice"), Some(r".\gone (no such account)")),
        (Some(r".\alice"), named(r".\gone"), Some(r".\alice")),
        // The same text is not looked up.
        (Some(r".\same"), named(r".\same"), Some(r".\same")),
        (None, User::Root, None),
        // Nor is one that differs in case alone: Windows' names have none.
        (Some(r"CORP\dave"), named(r"corp\DAVE"), Some(r"corp\DAVE")),
        // A `user.id` that names no account has no spelling: the regenerated definition reports it.
        (Some(r".\alice"), by_id(NOBODY), Some(r".\alice")),
    ] {
        let account = shown_account(&id, live.map(str::to_owned), &user, resolve, lookup).unwrap();
        assert_eq!(account.as_deref(), shown, "{live:?} for {user:?}");
    }

    // Whether the two differ is not known.
    for (live, user) in [
        (r".\bob", named("alice")),
        (r".\bob", User::Root),
        (r".\alice", named(r".\bob")),
        (r".\alice", by_id(BOB)),
    ] {
        let refused = shown_account(&id, Some(live.to_owned()), &user, resolve, lookup)
            .expect_err("an account that could not be checked is an error")
            .report()
            .to_string();
        assert!(
            refused.contains("could not check the account the service `frpc` is registered for")
                && refused.contains("no domain controller"),
            "{live} for {user:?}: {refused}"
        );
    }
}

/// An update names the registered account in the default log beside the new one only when it is another, by SID (SCM
/// stores `HOST\alice` as `.\alice`), and exists. A service that is not hosted has no such log, and its account is not
/// looked up (a lookup is a call to the system, and may fail for a reason that has nothing to do with the install).
#[skuld::test]
fn the_registered_account_is_kept_only_for_a_hosted_service_whose_account_changes() {
    let old = crate::backend::scm::sid::sid_from_parts(5, &[19]);
    let new = crate::backend::scm::sid::sid_from_parts(5, &[20]);
    let never = || -> Result<Option<Sid>> { panic!("the registered account was looked up") };
    let kept = |new: &Sid, registered: Option<&Sid>| {
        accounts_kept_before_change(true, new, || Ok(registered.cloned())).unwrap()
    };

    assert_eq!(
        accounts_kept_before_change(false, &new, never).unwrap(),
        None,
        "not hosted"
    );
    assert_eq!(kept(&old, Some(&old)), None, "the same account");
    assert_eq!(kept(&new, None), None, "the registered account is gone");
    assert_eq!(kept(&new, Some(&old)), Some(old.clone()), "hosted, changed");
    let unanswered = || Err(Error::os("resolve SID", std::io::Error::other("no domain controller")));
    assert!(
        accounts_kept_before_change(true, &new, unanswered).is_err(),
        "not known to be the same"
    );
}

/// The error for the service `frpc` whose registered account cannot be checked.
#[cfg(feature = "cli")]
pub(crate) fn unchecked_account() -> Error {
    let id = Id::try_from("frpc").unwrap();
    let unreachable = |_: &User| Err(Error::os("reach a domain controller", std::io::Error::other("denied")));
    shown_account(&id, Some(r".\bob".to_string()), &User::Root, unreachable, |_, _| {
        panic!("no account was looked up")
    })
    .expect_err("an account that could not be checked is an error")
}
