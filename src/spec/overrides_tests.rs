use std::collections::BTreeMap;

use super::{RawOverride, Supplied};
use crate::spec::BackendKind;
use crate::spec::field::Field;
use crate::spec::raw::RawSpec;
use crate::spec::stop_action::RawTimeout;
use crate::spec::user::RawUser;

fn parse(yaml: &str) -> Result<RawSpec, yaml_serde::Error> {
    RawSpec::parse(yaml)
}

/// The twelve field names an override may write, byte-exact with `OverrideWire`'s serde names.
const OVERRIDABLE_FIELDS: [&str; 12] = [
    "name",
    "command",
    "cwd",
    "env",
    "user",
    "restart",
    "restart-delay",
    "logs",
    "type",
    "protocol",
    "schedule",
    "stop-action",
];

#[skuld::test]
fn backend_specific_parses_a_per_backend_override() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    user: svc-frpc
    command: [/bin/frpc, --scm-only]
";
    let manifest = parse(yaml).expect("valid manifest should parse");
    let overrides = &manifest.backend_specific;
    let scm = overrides
        .get(&BackendKind::Scm)
        .expect("scm override should be present");

    assert_eq!(scm.user, Some(RawUser::Scalar("svc-frpc".to_string())));
    assert_eq!(
        scm.command.as_deref(),
        Some(&["/bin/frpc".to_string(), "--scm-only".to_string()][..])
    );
}

#[skuld::test]
fn a_daemon_without_backend_specific_has_no_overrides() {
    let yaml = "
id: frpc
command: [/bin/frpc]
";
    let manifest = parse(yaml).expect("valid manifest should parse");
    assert!(
        manifest.backend_specific.is_empty(),
        "an absent `backend-specific` should be an empty map, not a panic"
    );
}

#[skuld::test]
fn duplicate_backend_key_is_rejected() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    user: a
  scm:
    user: b
";
    let err = parse(yaml).unwrap_err();
    assert!(err.to_string().contains("scm"), "error should name `scm`: {err}");
}

#[skuld::test]
fn duplicate_env_key_is_rejected_in_a_base_spec() {
    // `env`'s values become a privileged service's environment, so the
    // insert-and-overwrite a typed `BTreeMap` would do is the one silent
    // loss this manifest surface cannot afford: the daemon would run with
    // an environment the author never wrote and cannot see they lost.
    let yaml = "
id: frpc
command: [/bin/frpc]
env:
  PORT: \"8080\"
  PORT: \"9090\"
";
    let err = parse(yaml).unwrap_err();
    assert!(err.to_string().contains("PORT"), "error should name `PORT`: {err}");
}

#[skuld::test]
fn duplicate_env_key_is_rejected_in_an_override() {
    // `raw.rs`'s `EnvVisitor` serves both positions, so base and override
    // cannot diverge on what counts as a duplicate.
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    env:
      PORT: \"8080\"
      PORT: \"9090\"
";
    let err = parse(yaml).unwrap_err();
    assert!(err.to_string().contains("PORT"), "error should name `PORT`: {err}");
}

#[skuld::test]
fn a_base_env_key_and_an_override_of_it_are_not_a_duplicate() {
    // The check is per-map, not across the merge: an override winning over
    // the base key by key is `merged_for`'s documented job.
    let yaml = "
id: frpc
command: [/bin/frpc]
env:
  PORT: \"8080\"
backend-specific:
  scm:
    env:
      PORT: \"9090\"
";
    let manifest = parse(yaml).expect("an override of a base env key is not a duplicate");
    let scm = manifest.backend_specific[&BackendKind::Scm]
        .env
        .as_ref()
        .expect("the override sets `env`");
    assert_eq!(scm["PORT"], "9090");
}

#[skuld::test]
fn unknown_backend_key_is_rejected() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  windwos:
    user: a
";
    let err = parse(yaml).unwrap_err();
    assert!(
        err.to_string().contains("windwos"),
        "error should name `windwos`: {err}"
    );
}

#[skuld::test]
fn unknown_field_in_an_override_is_rejected() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    bogus: true
";
    let err = parse(yaml).unwrap_err();
    assert!(err.to_string().contains("bogus"), "error should name `bogus`: {err}");
}

#[skuld::test]
fn a_backend_override_that_is_not_a_mapping_is_refused_in_user_terms() {
    for yaml in [
        "id: frpc\nbackend-specific:\n  scm: 5\n",
        "id: frpc\nbackend-specific:\n  scm: [a]\n",
        "id: frpc\nbackend-specific:\n  scm: text\n",
    ] {
        let err = parse(yaml).unwrap_err().to_string();
        assert!(
            err.contains("expected a mapping of backend-specific overrides"),
            "{yaml:?}: {err}"
        );
        assert!(!err.contains("RawOverride") && !err.contains("Wire"), "{yaml:?}: {err}");
    }
}

#[skuld::test]
fn an_override_cannot_nest_backend_specific() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    backend-specific:
      scm:
        user: a
";
    let err = parse(yaml).unwrap_err();
    assert!(
        err.to_string().contains("backend-specific"),
        "error should name `backend-specific`: {err}"
    );
}

#[skuld::test]
fn every_overridable_field_parses() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    name: Frpc Tunnel
    command: [/bin/frpc, --scm]
    cwd: /opt/frpc
    env:
      LOG: info
    user: svc-frpc
    restart: always
    restart-delay: 2s
    logs: /var/log/frpc.log
    type: task
    protocol: native
    schedule: 30 3 * * *
    stop-action: kill
";
    let manifest = parse(yaml).expect("valid manifest should parse");
    let scm = &manifest.backend_specific[&BackendKind::Scm];

    assert!(scm.name.is_some());
    assert!(scm.command.is_some());
    assert!(scm.cwd.is_some());
    assert!(scm.env.is_some());
    assert!(scm.user.is_some());
    assert!(scm.restart.is_some());
    assert!(scm.restart_delay.is_some());
    assert!(scm.logs.is_some());
    assert!(scm.daemon_type.is_some());
    assert!(scm.protocol.is_some());
    assert!(scm.schedule.is_some());
    assert!(scm.stop_action.is_some());
}

#[skuld::test]
fn explicit_null_is_rejected_for_every_overridable_field() {
    // Table-driven so no field can be added to `RawOverride` later without
    // a row here. The refusal comes from `no_null`'s scan, which is
    // schema-blind and so walks this subtree like any other; the wording
    // differs per field because `Slot` routes an override exactly like the
    // daemon it overrides — see `no_null`'s `Slot::value`. `env` is the one
    // row the typed parse answers first, for the reason it does in the base
    // position: a `null` is not the mapping its visitor asked for.
    for field in OVERRIDABLE_FIELDS {
        let yaml = format!(
            "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    {field}: null
"
        );
        let err = parse(&yaml).unwrap_err();
        let expected = match field {
            "command" => "an explicit `null` is not a command",
            "env" => "invalid type: unit value, expected a mapping of environment variable name to value",
            "user" => "an explicit `null` is not a user",
            "stop-action" => "an explicit `null` is not a stop action",
            _ => "an explicit `null` is not a way to unset this field",
        };
        assert!(
            err.to_string().contains(expected),
            "field `{field}`: expected `{expected}`, got: {err}"
        );
    }
}

/// The scan is schema-blind, so it reaches an override's containers and its
/// `user.id` too — positions no test could reach before `backend-specific`
/// existed, because the typed parse refused the key as unknown first. Each
/// row names what that position is, not "this field".
#[skuld::test]
fn a_null_container_or_account_id_in_an_override_is_rejected() {
    let cases = [
        ("    command:\n", "an explicit `null` is not a command"),
        (
            "    env: null\n",
            "invalid type: unit value, expected a mapping of environment variable name to value",
        ),
        ("    env:\n", "an explicit `null` is not an environment block"),
        ("    user:\n", "an explicit `null` is not a user"),
        ("    user:\n      id: null\n", "an explicit `null` is not an account id"),
    ];
    for (block, expected) in cases {
        let yaml = format!("id: frpc\ncommand: [/bin/frpc]\nbackend-specific:\n  scm:\n{block}");
        let err = parse(&yaml).unwrap_err().to_string();
        assert!(err.contains(expected), "`{block}`: expected `{expected}`, got: {err}");
    }
}

/// An override block written with no body at all, at either level. Both are
/// YAML nulls, and neither is the empty override the author might have
/// meant — `scm: {}` is how that is written.
#[skuld::test]
fn an_empty_backend_specific_body_is_rejected() {
    for (yaml, expected) in [
        (
            "id: frpc\ncommand: [/bin/frpc]\nbackend-specific:\n",
            "an explicit `null` is not a set of backend overrides",
        ),
        (
            "id: frpc\ncommand: [/bin/frpc]\nbackend-specific:\n  scm:\n",
            "an explicit `null` is not a backend override",
        ),
    ] {
        let err = parse(yaml).unwrap_err().to_string();
        assert!(err.contains(expected), "expected `{expected}`, got: {err}");
    }
}

/// A refusal inside an override has to name the override, not the daemon:
/// the key path is the only thing telling an author which of three blocks
/// to look in.
#[skuld::test]
fn a_refusal_inside_an_override_names_the_backend_and_the_line() {
    let yaml = "\
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    env:
      A: null
";
    let err = parse(yaml).unwrap_err().to_string();
    assert!(
        err.contains("backend-specific.scm.env.A"),
        "should name the path: {err}"
    );
    assert!(err.contains("line 6"), "should name the line: {err}");
}

#[skuld::test]
fn a_null_command_element_in_an_override_is_rejected() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    command: [null]
";
    let err = parse(yaml).unwrap_err();
    assert!(
        err.to_string().contains("an explicit `null` is not a command element"),
        "{err}"
    );
}

#[skuld::test]
fn a_null_user_name_in_an_override_is_rejected() {
    // The override twin of `raw_tests.rs`'s base-position test: both fields
    // hold a `RawUser`, so one guard covers both, and this is the assertion
    // that it does.
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    user:
      name: null
";
    let err = parse(yaml).unwrap_err();
    assert!(
        err.to_string().contains("an explicit `null` is not a username"),
        "{err}"
    );
}

#[skuld::test]
fn null_env_values_in_an_override_are_rejected() {
    for spelling in ["null", "~", ""] {
        let yaml = format!(
            "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    env:
      A: {spelling}
"
        );
        let err = parse(&yaml).unwrap_err();
        assert!(
            err.to_string()
                .contains("an explicit `null` is not an environment value"),
            "spelling `{spelling}`: got {err}"
        );
    }
}

#[skuld::test]
fn an_empty_env_value_in_an_override_is_accepted() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    env:
      A: \"\"
";
    let manifest = parse(yaml).expect("an empty env value should parse");
    let env = manifest.backend_specific[&BackendKind::Scm]
        .env
        .as_ref()
        .expect("env should be present");
    assert_eq!(env.get("A"), Some(&String::new()));
}

#[skuld::test]
fn null_env_keys_in_an_override_are_rejected() {
    let cases = [
        (
            "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    env:
      null: v
",
            "unquoted `null` key",
        ),
        (
            "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    env:
      ~: v
",
            "unquoted `~` key",
        ),
        (
            "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    env:
      ?
      : v
",
            "explicit empty key",
        ),
    ];
    for (yaml, label) in cases {
        let err = parse(yaml).unwrap_err();
        assert!(
            err.to_string()
                .contains("an explicit `null` is not an environment variable name"),
            "{label}: got {err}"
        );
    }
}

#[skuld::test]
fn a_quoted_null_env_key_is_accepted() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    env:
      \"null\": v
";
    let manifest = parse(yaml).expect("a quoted `null` key should parse");
    let env = manifest.backend_specific[&BackendKind::Scm]
        .env
        .as_ref()
        .expect("env should be present");
    assert_eq!(env.get("null"), Some(&"v".to_string()));
}

#[skuld::test]
fn a_daemon_with_no_command_parses() {
    let yaml = "
id: frpc
name: frpc
backend-specific:
  scm: {}
";
    let manifest = parse(yaml).expect("a manifest with no `command` anywhere should still parse");
    assert_eq!(manifest.command, None);
    assert_eq!(manifest.backend_specific[&BackendKind::Scm].command, None);
}

#[skuld::test]
fn unquoted_scalars_coerce_in_an_override_exactly_as_in_the_base() {
    // The base-position half of this property — nine scalar shapes, not
    // three — is `load_preserves_authored_scalar_text_alongside_interpolation`
    // in `resolve_tests.rs`. This is the override-position half: an
    // unquoted scalar still coerces to its authored text through `no_null`,
    // exactly as it does through the base's plain `String`/`Vec<String>`
    // deserializer.
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    name: 42
    command: [/bin/sleep, 30]
    env:
      PORT: 8080
";
    let manifest = parse(yaml).expect("unquoted scalars should coerce, not fail");
    let scm = &manifest.backend_specific[&BackendKind::Scm];

    assert_eq!(scm.name.as_deref(), Some("42"));
    assert_eq!(
        scm.command.as_deref(),
        Some(&["/bin/sleep".to_string(), "30".to_string()][..])
    );
    let env: &BTreeMap<String, String> = scm.env.as_ref().unwrap();
    assert_eq!(env.get("PORT"), Some(&"8080".to_string()));
}

// Sanity: `RawOverride`'s `Default` is the empty override — every field
// `None`, so merging one changes nothing.
#[skuld::test]
fn raw_override_default_is_empty() {
    let ovr = RawOverride::default();
    assert_eq!(ovr.name, None);
    assert_eq!(ovr.command, None);
    assert_eq!(ovr.env, None);
}

// Merge ===============================================================================================================

#[skuld::test]
fn merge_replaces_scalar_fields() {
    let yaml = "
id: frpc
name: base-name
command: [/bin/frpc]
user: base-user
backend-specific:
  scm:
    name: scm-name
    user: scm-user
";
    let spec = parse(yaml).expect("valid manifest should parse");
    let (merged, _supplied) = spec.merged_for(BackendKind::Scm);
    assert_eq!(merged.name.as_deref(), Some("scm-name"));
    assert_eq!(merged.user, Some(RawUser::Scalar("scm-user".to_string())));
}

#[skuld::test]
fn merge_replaces_the_whole_command_vector() {
    let yaml = "
id: frpc
command: [/bin/frpc, --base]
backend-specific:
  scm:
    command: [/bin/frpc-scm]
";
    let spec = parse(yaml).expect("valid manifest should parse");
    let (merged, _supplied) = spec.merged_for(BackendKind::Scm);
    assert_eq!(merged.command.as_deref(), Some(&["/bin/frpc-scm".to_string()][..]));
}

/// Windows holds one variable for `Path` and `PATH`, so the block's is the only one left there. Elsewhere they are two.
#[skuld::test]
fn an_override_replaces_an_env_name_in_another_case_on_windows_alone() {
    let yaml = "
id: frpc
command: [/bin/frpc]
env:
  KEPT: base
  Path: base
backend-specific:
  scm:
    env:
      PATH: block
  systemd:
    env:
      PATH: block
";
    let spec = parse(yaml).expect("valid manifest should parse");
    let env = |backend| {
        let (merged, _) = spec.merged_for(backend);
        merged
            .env
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
    };

    assert_eq!(env(BackendKind::Scm), ["KEPT=base", "PATH=block"]);
    assert_eq!(env(BackendKind::Systemd), ["KEPT=base", "PATH=block", "Path=base"]);
}

#[cfg(windows)]
#[skuld::test]
fn windows_says_which_env_names_are_one() {
    for (a, b, same) in [
        ("Path", "PATH", true),
        ("Ä", "ä", true),
        ("ᾳ", "ᾼ", true),
        ("Path", "Paths", false),
        ("ſ", "S", false),
        ("ς", "Σ", false),
        ("ß", "ẞ", false),
    ] {
        assert_eq!(super::same_env_name(a, b), same, "{a} {b}");
    }
}

#[skuld::test]
fn merge_unions_env_with_the_override_winning() {
    let yaml = "
id: frpc
command: [/bin/frpc]
env:
  A: \"1\"
  B: \"2\"
backend-specific:
  scm:
    env:
      B: \"3\"
      C: \"4\"
";
    let spec = parse(yaml).expect("valid manifest should parse");
    let (merged, _supplied) = spec.merged_for(BackendKind::Scm);
    let expected: BTreeMap<String, String> = [("A", "1"), ("B", "3"), ("C", "4")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    assert_eq!(merged.env, expected);
}

#[skuld::test]
fn merge_leaves_fields_the_override_does_not_mention() {
    let yaml = "
id: frpc
command: [/bin/frpc]
cwd: /opt/frpc
backend-specific:
  scm:
    user: svc-frpc
";
    let spec = parse(yaml).expect("valid manifest should parse");
    let (merged, _supplied) = spec.merged_for(BackendKind::Scm);
    assert_eq!(merged.cwd.as_deref(), Some("/opt/frpc"));
}

#[skuld::test]
fn merge_of_a_backend_with_no_override_returns_the_base() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    user: svc-frpc
";
    let spec = parse(yaml).expect("valid manifest should parse");
    let (merged, supplied) = spec.merged_for(BackendKind::Systemd);
    assert_eq!(merged, spec.without_overrides());
    assert_eq!(supplied, Supplied::NONE);
}

#[skuld::test]
fn a_merged_spec_carries_no_overrides() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    user: svc-frpc
";
    let spec = parse(yaml).expect("valid manifest should parse");
    let (merged, _supplied) = spec.merged_for(BackendKind::Scm);
    assert!(merged.backend_specific.is_empty());
    assert!(spec.without_overrides().backend_specific.is_empty());
}

#[skuld::test]
fn the_id_survives_every_merge() {
    let yaml = "
id: frpc
command: [/bin/frpc]
backend-specific:
  scm:
    user: svc-frpc
";
    let spec = parse(yaml).expect("valid manifest should parse");
    for backend in BackendKind::ALL {
        assert_eq!(spec.merged_for(backend).0.id, "frpc", "{backend}");
    }
    assert_eq!(spec.without_overrides().id, "frpc");
}

#[skuld::test]
fn supplied_records_the_fields_and_env_names_only_when_the_override_wrote_them() {
    let yaml = "
id: frpc
command: [/bin/frpc]
user: base-user
env:
  BASE: \"1\"
backend-specific:
  scm:
    user: svc-frpc
  systemd:
    cwd: /opt/frpc
    env:
      OVERRIDE: \"2\"
";
    let spec = parse(yaml).expect("valid manifest should parse");
    let (_merged, supplied) = spec.merged_for(BackendKind::Scm);
    assert_eq!(
        supplied,
        Supplied {
            user: true,
            ..Supplied::NONE
        }
    );
    let (_merged, supplied) = spec.merged_for(BackendKind::Systemd);
    assert_eq!(
        supplied,
        Supplied {
            cwd: true,
            env: ["OVERRIDE".to_string()].into(),
            ..Supplied::NONE
        }
    );
    assert!(
        supplied.supplies(&Field::EnvKey("OVERRIDE".into())) && supplied.supplies(&Field::EnvValue("OVERRIDE".into()))
    );
    assert!(!supplied.supplies(&Field::EnvKey("BASE".into())) && !supplied.supplies(&Field::User));
    assert!(supplied.supplies(&Field::Cwd));
    assert!(
        !supplied.supplies(&Field::Logs) && !supplied.supplies(&Field::Name) && !supplied.supplies(&Field::Command(0))
    );
}

// The direct guard on the defect `Supplied` exists to prevent: without it,
// every field of this base spec — including `user: {id: 1000}`, the
// published-interface example from `README.md` — would be handed to
// `BackendKind::Systemd.error` as if `systemd:` had written it.
#[skuld::test]
fn supplied_is_none_for_a_backend_with_no_block() {
    let yaml = "
id: frpc
name: base-name
command: [/bin/frpc]
cwd: /opt/frpc
env:
  A: \"1\"
user:
  id: 1000
restart: always
restart-delay: 2s
logs: /var/log/frpc.log
protocol: plain
backend-specific:
  scm:
    user: svc-frpc
";
    let spec = parse(yaml).expect("valid manifest should parse");
    let (_merged, supplied) = spec.merged_for(BackendKind::Systemd);
    assert_eq!(supplied, Supplied::NONE);
}

// `stop-action` =======================================================================================================

#[skuld::test]
fn an_override_supplies_the_stop_action_leaves_it_wrote_and_merges_them_over_the_base() {
    let yaml = "id: d\ncommand: [/x]\nstop-action: {send-signal: quit, timeout: 90s}\nbackend-specific:\n  systemd: {stop-action: {timeout: null}}\n  launchd: {stop-action: terminate}\n";
    let spec = parse(yaml).expect("valid manifest should parse");

    let (merged, supplied) = spec.merged_for(BackendKind::Systemd);
    assert_eq!(
        supplied,
        Supplied {
            stop_timeout: true,
            ..Supplied::NONE
        }
    );
    let action = merged.stop_action.unwrap();
    assert_eq!(action.send_signal.as_deref(), Some("quit"));
    assert_eq!(action.timeout, Some(RawTimeout::Null));

    let (merged, supplied) = spec.merged_for(BackendKind::Launchd);
    assert_eq!(
        supplied,
        Supplied {
            stop_signal: true,
            ..Supplied::NONE
        }
    );
    let action = merged.stop_action.unwrap();
    assert_eq!(action.send_signal.as_deref(), Some("terminate"));
    assert_eq!(action.timeout, Some(RawTimeout::Text("90s".to_string())));

    // No entry: the base, supplying nothing.
    let (merged, supplied) = spec.merged_for(BackendKind::Scm);
    assert_eq!(supplied, Supplied::NONE);
    assert_eq!(merged.stop_action, spec.stop_action);
    assert_eq!(spec.without_overrides().stop_action, spec.stop_action);
}

#[skuld::test]
fn an_override_may_write_a_stop_action_the_base_lacks() {
    let spec = parse("id: d\ncommand: [/x]\nbackend-specific:\n  systemd: {stop-action: kill}\n").unwrap();
    assert_eq!(spec.merged_for(BackendKind::Scm).0.stop_action, None);
    let action = spec.merged_for(BackendKind::Systemd).0.stop_action.unwrap();
    assert_eq!(action.send_signal.as_deref(), Some("kill"));
    assert_eq!(action.timeout, None);
}
