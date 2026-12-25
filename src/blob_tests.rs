use std::fmt;

use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

use super::*;
use crate::spec::HashSeed;
use crate::spec::test_support::{abs, program};
use crate::testing::service_fields;

// Fixtures ============================================================================================================

fn full_spec() -> DaemonSpec {
    ServiceSpec::new(ServiceFields {
        common: DaemonFields {
            id: Id::try_from("frpc").unwrap(),
            name: "Frpc Tunnel".to_string(),
            command: vec![program("frpc"), "-c".to_string(), "frpc.toml".to_string()],
            cwd: Some(abs("opt/frpc")),
            env: BTreeMap::from([
                ("RUST_LOG".to_string(), "info".to_string()),
                ("URL".to_string(), "http://x/a%20b".to_string()),
            ]),
            user: User::Name("svc-frpc".to_string()),
            logs: Some(abs("var/log/frpc.log")),
        },
        restart: Restart::Always,
        restart_delay: Some(Duration::new(2, 500_000_000)),
        protocol: Protocol::Native,
        stop_action: Default::default(),
    })
    .map(DaemonSpec::from)
    .unwrap()
}

fn minimal_spec() -> DaemonSpec {
    ServiceSpec::new(ServiceFields {
        common: DaemonFields {
            id: Id::try_from("frpc").unwrap(),
            name: "frpc".to_string(),
            command: vec![program("frpc")],
            cwd: None,
            env: BTreeMap::new(),
            user: User::Root,
            logs: None,
        },
        restart: Restart::Never,
        restart_delay: None,
        protocol: Protocol::Plain,
        stop_action: Default::default(),
    })
    .map(DaemonSpec::from)
    .unwrap()
}

/// A spec with no `cwd` or `logs`, so the only host-dependent part of its wire bytes is
/// `command[0]` (`PathBuf`'s `Display`/`to_string_lossy` differs by separator). Used only by
/// `blob_wire_names_are_pinned`, which splices that program into the expected JSON.
fn golden_spec() -> DaemonSpec {
    ServiceSpec::new(ServiceFields {
        common: DaemonFields {
            id: Id::try_from("frpc").unwrap(),
            name: "Frpc Tunnel".to_string(),
            command: vec![program("frpc"), "-c".to_string(), "frpc.toml".to_string()],
            cwd: None,
            env: BTreeMap::from([
                ("RUST_LOG".to_string(), "info".to_string()),
                ("URL".to_string(), "http://x/a%20b".to_string()),
            ]),
            user: User::Name("svc-frpc".to_string()),
            logs: None,
        },
        restart: Restart::Always,
        restart_delay: Some(Duration::new(2, 500_000_000)),
        protocol: Protocol::Native,
        stop_action: Default::default(),
    })
    .map(DaemonSpec::from)
    .unwrap()
}

fn base_wire_spec() -> WireService {
    WireService {
        id: "frpc".to_string(),
        name: "frpc".to_string(),
        command: vec![program("frpc")],
        cwd: Some(abs("opt/frpc").to_string_lossy().into_owned()),
        env: BTreeMap::from([("RUST_LOG".to_string(), "info".to_string())]),
        user: WireUser::Root,
        restart: WireRestart::Never,
        restart_delay: None,
        logs: Some(abs("var/log/frpc.log").to_string_lossy().into_owned()),
        kind: WireKind::Simple,
        stop_action: WireStopAction::default(),
    }
}

fn encode_wire_envelope(envelope: &WireEnvelope) -> String {
    BASE64.encode(serde_json::to_vec(envelope).expect("WireEnvelope should always serialize"))
}

// Round trip ==========================================================================================================

#[skuld::test]
fn encode_decode_round_trips() {
    for spec in [full_spec(), minimal_spec()] {
        let blob = decode(&encode(&spec)).expect("an encoded valid spec should decode");
        assert_eq!(blob.schema, SCHEMA);
        assert_eq!(blob.version, crate::version());
        assert_eq!(blob.spec, spec);
    }

    let users = [
        User::Root,
        User::Name("svc-frpc".to_string()),
        User::Id(AccountId::Uid(1000)),
        User::Id(AccountId::Sid(
            "S-1-5-21-1004336348-1177238915-682003330-512".to_string(),
        )),
    ];
    for user in users {
        let mut spec = service_fields(minimal_spec());
        spec.common.user = user.clone();
        let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
        let blob = decode(&encode(&spec)).expect("an encoded valid spec should decode");
        assert_eq!(blob.spec.common().user, user);
    }
}

// Metadata text =======================================================================================================

#[skuld::test]
fn metadata_text_is_four_lines_and_parses_back() {
    for spec in [full_spec(), minimal_spec()] {
        let text = metadata_text(&spec);
        assert_eq!(text.lines().count(), 4, "{text:?}");
        assert!(text.starts_with("Marker: goetia\nSchema: 2\nVersion: "), "{text:?}");
        assert!(!text.ends_with('\n'), "no trailing line break: {text:?}");
        assert_eq!(parse_metadata_text(&text).unwrap().spec, spec);
    }
}

#[skuld::test]
fn metadata_text_parses_with_crlf_line_ends() {
    let spec = full_spec();
    let text = metadata_text(&spec).replace('\n', "\r\n");
    assert_eq!(parse_metadata_text(&text).unwrap().spec, spec);
}

#[skuld::test]
fn metadata_text_with_a_wrong_marker_or_a_missing_or_extra_line_is_refused() {
    let text = metadata_text(&minimal_spec());
    let wrong_marker = text.replacen("Marker: goetia", "Marker: other", 1);
    let missing = text.lines().take(3).collect::<Vec<_>>().join("\n");
    let extra = format!("{text}\nSpec: again");
    for bad in [wrong_marker, missing, extra] {
        let err = parse_metadata_text(&bad).expect_err(&bad);
        assert!(matches!(err, Error::Blob { .. }), "{err:?}");
    }
}

// Tasks ===============================================================================================================

const GOLDEN_HOST: &str = "build-host";

fn task_with(schedule: Option<&str>) -> DaemonSpec {
    task_on(GOLDEN_HOST, schedule)
}

/// A task whose `H` resolves for `hostname`.
fn task_on(hostname: &str, schedule: Option<&str>) -> DaemonSpec {
    let id = Id::try_from("nightly").unwrap();
    let schedule = schedule.map(|text| Schedule::parse(text, &HashSeed { hostname, id: &id }).unwrap());
    TaskSpec::new(TaskFields {
        common: DaemonFields {
            id,
            name: "Nightly".to_string(),
            command: vec![program("backup")],
            cwd: None,
            env: BTreeMap::new(),
            user: User::Root,
            logs: None,
        },
        schedule,
        stop_action: Default::default(),
    })
    .map(DaemonSpec::from)
    .unwrap()
}

/// `encoded` with its spec object edited by `edit`, and nothing else changed.
fn tampered(encoded: &str, edit: impl FnOnce(&mut serde_json::Map<String, Value>)) -> String {
    let mut value: Value = serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap();
    edit(value["spec"].as_object_mut().unwrap());
    BASE64.encode(serde_json::to_vec(&value).unwrap())
}

#[skuld::test]
fn task_blob_golden() {
    let program = serde_json::to_string(&program("backup")).unwrap();
    let expected = format!(
        r#"{{"schema":2,"spec":{{"command":[{program}],"cwd":null,"env":{{}},"id":"nightly","logs":null,"name":"Nightly","schedule":{{"day_of_month":{{"restricted":false,"values":[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31]}},"day_of_week":{{"restricted":false,"values":[0,1,2,3,4,5,6]}},"hour":{{"restricted":true,"values":[3]}},"minute":{{"restricted":true,"values":[30]}},"month":{{"restricted":false,"values":[1,2,3,4,5,6,7,8,9,10,11,12]}},"text":"30 3 * * *"}},"stop_action":{{"send_signal":"terminate","timeout_secs":30}},"type":"task","user":{{"kind":"root"}}}},"version":"0.1.0"}}"#
    );
    let spec = task_with(Some("30 3 * * *"));

    assert_eq!(encode_with_version(&spec, "0.1.0"), BASE64.encode(expected));
    assert_eq!(decode(&encode(&spec)).unwrap().spec, spec);
}

#[skuld::test]
fn task_blob_with_h_golden() {
    // `build-host`, `nightly`: `H H` resolves to minute 13, hour 2 (the vectors in the spec).
    let program = serde_json::to_string(&program("backup")).unwrap();
    let expected = format!(
        r#"{{"schema":2,"spec":{{"command":[{program}],"cwd":null,"env":{{}},"id":"nightly","logs":null,"name":"Nightly","schedule":{{"day_of_month":{{"restricted":false,"values":[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31]}},"day_of_week":{{"restricted":false,"values":[0,1,2,3,4,5,6]}},"hour":{{"restricted":true,"values":[2]}},"minute":{{"restricted":true,"values":[13]}},"month":{{"restricted":false,"values":[1,2,3,4,5,6,7,8,9,10,11,12]}},"text":"H H * * *"}},"stop_action":{{"send_signal":"terminate","timeout_secs":30}},"type":"task","user":{{"kind":"root"}}}},"version":"0.1.0"}}"#
    );
    let spec = task_with(Some("H H * * *"));

    assert_eq!(encode_with_version(&spec, "0.1.0"), BASE64.encode(expected));
    assert_eq!(decode(&encode(&spec)).unwrap().spec, spec);
}

#[skuld::test]
fn equal_picks_encode_to_equal_bytes() {
    // `host0` and `host1` hash differently and both pick 0 of `H(0-1)`.
    let (a, b) = (
        task_on("host0", Some("H(0-1) * * * *")),
        task_on("host1", Some("H(0-1) * * * *")),
    );
    assert_eq!(a, b);
    assert_eq!(encode(&a), encode(&b));
}

#[skuld::test]
fn task_blob_without_schedule_round_trips() {
    let spec = task_with(None);
    let blob = decode(&encode(&spec)).unwrap();

    assert_eq!(blob.spec, spec);
    let json: Value = serde_json::from_slice(&BASE64.decode(encode(&spec)).unwrap()).unwrap();
    assert_eq!(json["spec"]["schedule"], Value::Null);
}

#[skuld::test]
fn task_blob_with_restart_is_refused() {
    let encoded = tampered(&encode(&task_with(None)), |spec| {
        spec.insert("restart".to_string(), Value::from("never"));
    });

    let err = decode(&encoded).unwrap_err();

    assert!(matches!(err, Error::Blob { .. }), "{err:?}");
}

#[skuld::test]
fn service_blob_with_schedule_is_refused() {
    let encoded = tampered(&encode(&minimal_spec()), |spec| {
        spec.insert("schedule".to_string(), Value::Null);
    });

    let err = decode(&encoded).unwrap_err();

    assert!(matches!(err, Error::Blob { .. }), "{err:?}");
}

#[skuld::test]
fn blob_without_type_is_a_service() {
    let program = serde_json::to_string(&program("frpc")).unwrap();
    let json = format!(
        r#"{{"schema":1,"spec":{{"command":[{program},"-c","frpc.toml"],"cwd":null,"env":{{"RUST_LOG":"info","URL":"http://x/a%20b"}},"id":"frpc","kind":"managed","logs":null,"name":"Frpc Tunnel","restart":"always","restart_delay":{{"nanos":500000000,"secs":2}},"user":{{"kind":"name","name":"svc-frpc"}}}},"version":"0.1.0"}}"#
    );

    let blob = decode(&BASE64.encode(json)).unwrap();

    // Written before `stop-action`: `schema` 1 and no `stop_action`, which reads as the default.
    assert_eq!(blob.schema, 1);
    assert_eq!(blob.spec, golden_spec());
    assert!(matches!(blob.spec, DaemonSpec::Service(_)));
}

/// `stop_action` defaults only for the schema before it existed: a blob that says it has one and has
/// none is malformed, whatever its kind.
#[skuld::test]
fn a_blob_of_the_current_schema_without_a_stop_action_is_malformed() {
    for spec in [minimal_spec(), task_with(None)] {
        let encoded = tampered(&encode(&spec), |spec| {
            spec.remove("stop_action");
        });

        let err = decode(&encoded).unwrap_err();

        assert!(
            matches!(err, Error::Blob { .. }) && err.to_string().contains("stop_action"),
            "{err:?}"
        );
    }
}

#[skuld::test]
fn schema_0_is_refused_as_unsupported() {
    let mut value: Value = serde_json::from_slice(&BASE64.decode(encode(&minimal_spec())).unwrap()).unwrap();
    value["schema"] = Value::from(0);

    let err = decode(&BASE64.encode(serde_json::to_vec(&value).unwrap())).unwrap_err();

    assert!(err.to_string().contains("unsupported blob schema 0"), "{err}");
}

#[skuld::test]
fn a_task_blob_with_an_unknown_type_or_a_missing_field_is_refused() {
    let unknown = tampered(&encode(&task_with(None)), |spec| {
        spec.insert("type".to_string(), Value::from("job"));
    });
    let missing = tampered(&encode(&task_with(None)), |spec| {
        spec.remove("command");
    });

    for encoded in [unknown, missing] {
        let err = decode(&encoded).unwrap_err();
        assert!(matches!(err, Error::Blob { .. }), "{err:?}");
    }
}

#[skuld::test]
fn a_task_blob_with_a_content_defect_is_invalid() {
    let bad_field = tampered(&encode(&task_with(None)), |spec| {
        spec.insert("command".to_string(), Value::Array(vec![]));
    });
    let bad_schedule = tampered(&encode(&task_with(Some("30 3 * * *"))), |spec| {
        spec["schedule"]["minute"]["values"] = Value::from(vec![60]);
    });

    for encoded in [bad_field, bad_schedule] {
        let err = decode(&encoded).unwrap_err();
        assert!(matches!(err, Error::Invalid { .. }), "{err:?}");
    }
}

// Determinism and canonical form ======================================================================================

#[skuld::test]
fn encode_is_deterministic() {
    let spec = full_spec();
    assert_eq!(
        encode(&spec),
        encode(&spec),
        "encoding the same spec twice must be byte-identical"
    );

    let a = full_spec();
    let b = full_spec();
    assert_eq!(
        encode(&a),
        encode(&b),
        "two independently-constructed equal specs must give byte-identical output"
    );
}

#[skuld::test]
fn encode_is_key_sorted_at_every_level() {
    let encoded = encode(&full_spec());
    let bytes = BASE64.decode(&encoded).expect("encode's output must be valid base64");
    let text = String::from_utf8(bytes).expect("decoded bytes must be valid utf-8");
    let value: OrderedValue = serde_json::from_str(&text).expect("decoded text must be valid json");
    assert_object_keys_sorted(&value);
}

#[skuld::test]
fn blob_wire_names_are_pinned() {
    // Golden-bytes assertion: if this fails after an intentional wire
    // change, update the JSON below, and confirm the change was
    // intentional (a rename in `DaemonSpec` should not silently do this).
    let program = serde_json::to_string(&program("frpc")).unwrap();
    let expected = format!(
        r#"{{"schema":2,"spec":{{"command":[{program},"-c","frpc.toml"],"cwd":null,"env":{{"RUST_LOG":"info","URL":"http://x/a%20b"}},"id":"frpc","kind":"managed","logs":null,"name":"Frpc Tunnel","restart":"always","restart_delay":{{"nanos":500000000,"secs":2}},"stop_action":{{"send_signal":"terminate","timeout_secs":30}},"user":{{"kind":"name","name":"svc-frpc"}}}},"version":"0.1.0"}}"#
    );
    assert_eq!(encode_with_version(&golden_spec(), "0.1.0"), BASE64.encode(expected));
}

#[skuld::test]
fn the_blob_alphabet_is_standard_and_padded() {
    // `+`, `/` and `=` tell STANDARD from the URL-safe and unpadded variants. U+0FFF is the bytes
    // `E0 BF BF`, which encode to `+/` when they start a 3-byte group. The program path's length
    // (host-defined) moves that alignment, so the name holds the character at three offsets and
    // three lengths are encoded to reach every padding.
    let encoded: Vec<String> = (0..3)
        .map(|extra| {
            let spec = ServiceSpec::new(ServiceFields {
                common: DaemonFields {
                    name: format!("\u{0FFF}a\u{0FFF}a\u{0FFF}{}", "z".repeat(extra)),
                    ..service_fields(minimal_spec()).common
                },
                ..service_fields(minimal_spec())
            })
            .map(DaemonSpec::from)
            .unwrap();
            encode(&spec)
        })
        .collect();
    assert!(encoded.iter().any(|blob| blob.contains('+')), "{encoded:?}");
    assert!(encoded.iter().any(|blob| blob.contains('/')), "{encoded:?}");
    assert!(encoded.iter().any(|blob| blob.ends_with('=')), "{encoded:?}");
    assert!(encoded.iter().all(|blob| !blob.contains(['-', '_'])), "{encoded:?}");
}

// Schema and invariant re-validation ==================================================================================

#[skuld::test]
fn decode_rejects_unknown_schema() {
    let envelope = WireEnvelope {
        schema: SCHEMA + 1,
        version: "0.1.0".to_string(),
        spec: base_wire_spec().into(),
    };
    let err = decode(&encode_wire_envelope(&envelope)).expect_err("an unknown schema must be rejected");
    let message = err.to_string();
    assert!(
        message.contains(&(SCHEMA + 1).to_string()),
        "message should name the found schema: {message}"
    );
    assert!(
        message.contains(&SCHEMA.to_string()),
        "message should name the supported schema: {message}"
    );
}

#[skuld::test]
fn an_unknown_schema_is_refused_whatever_else_the_envelope_holds() {
    // A later schema may reshape or add to any member: the schema alone decides.
    let edits: [fn(&mut Value); 3] = [
        |value| value["spec"]["added_later"] = Value::from(true),
        |value| value["version"] = Value::from(serde_json::Map::new()),
        |value| {
            let spec = value.as_object_mut().unwrap().remove("spec").unwrap();
            value["payload"] = spec;
        },
    ];
    for edit in edits {
        let mut value: Value = serde_json::from_slice(&BASE64.decode(encode(&minimal_spec())).unwrap()).unwrap();
        value["schema"] = Value::from(SCHEMA + 1);
        edit(&mut value);

        let err = decode(&BASE64.encode(serde_json::to_vec(&value).unwrap())).unwrap_err();

        assert!(err.to_string().contains("unsupported blob schema"), "{err}");
    }
}

#[skuld::test]
fn an_envelope_with_an_extra_member_is_refused() {
    let mut value: Value = serde_json::from_slice(&BASE64.decode(encode(&minimal_spec())).unwrap()).unwrap();
    value["extra"] = Value::from(true);

    let err = decode(&BASE64.encode(serde_json::to_vec(&value).unwrap())).unwrap_err();

    assert!(matches!(err, Error::Blob { .. }), "{err:?}");
}

#[skuld::test]
fn a_task_blob_field_whose_values_are_not_strictly_ascending_is_invalid() {
    // Each would equal the right field once read as a set: only the order and the repeat are wrong.
    for (text, values) in [
        ("30 3 * * *", vec![30, 30]),
        ("*/15 * * * *", vec![30, 0, 15, 45]),
        ("*/15 * * * *", vec![0, 15, 15, 30, 45]),
    ] {
        let encoded = tampered(&encode(&task_with(Some(text))), |spec| {
            spec["schedule"]["minute"]["values"] = Value::from(values.clone());
        });

        let err = decode(&encoded).unwrap_err();

        match err {
            Error::Invalid { message, .. } => assert!(message.contains("minute"), "{message}"),
            other => panic!("{text:?} {values:?}: expected Error::Invalid, got {other:?}"),
        }
    }
}

#[skuld::test]
#[allow(clippy::type_complexity)]
fn decode_rejects_invariant_violations() {
    let cases: Vec<(&str, Box<dyn Fn(&mut WireService)>, &str)> = vec![
        (
            "empty command",
            Box::new(|s: &mut WireService| s.command = vec![]),
            "command",
        ),
        (
            "relative command[0]",
            Box::new(|s: &mut WireService| s.command = vec!["frpc".to_string()]),
            "command[0]",
        ),
        (
            "relative cwd",
            Box::new(|s: &mut WireService| s.cwd = Some("relative/dir".to_string())),
            "cwd",
        ),
        (
            "relative logs",
            Box::new(|s: &mut WireService| s.logs = Some("relative/logs".to_string())),
            "logs",
        ),
        (
            "control character in name",
            Box::new(|s: &mut WireService| s.name = "bad\u{1}name".to_string()),
            "name",
        ),
        (
            "control character in a command argument",
            Box::new(|s: &mut WireService| s.command = vec!["bad\u{1}arg".to_string()]),
            "command",
        ),
        (
            "invalid id pattern",
            Box::new(|s: &mut WireService| s.id = "bad/id".to_string()),
            "pattern",
        ),
        (
            "env key containing `=`",
            Box::new(|s: &mut WireService| {
                s.env.insert("KEY=1".to_string(), "v".to_string());
            }),
            "=",
        ),
        (
            "control character in an env value",
            Box::new(|s: &mut WireService| {
                s.env.insert("KEY".to_string(), "bad\u{1}value".to_string());
            }),
            "env",
        ),
        (
            "control character in user.name",
            Box::new(|s: &mut WireService| {
                s.user = WireUser::Name {
                    name: "bad\u{1}name".to_string(),
                }
            }),
            "user",
        ),
        (
            "control character in user.id (sid)",
            Box::new(|s: &mut WireService| {
                s.user = WireUser::Sid {
                    sid: "bad\u{1}sid".to_string(),
                }
            }),
            "user",
        ),
        (
            "restart_delay nanos out of range",
            Box::new(|s: &mut WireService| {
                s.restart_delay = Some(WireDuration {
                    secs: 1,
                    nanos: 2_000_000_000,
                })
            }),
            "restart_delay",
        ),
        (
            "restart_delay that would overflow `Duration::new`",
            Box::new(|s: &mut WireService| {
                s.restart_delay = Some(WireDuration {
                    secs: u64::MAX,
                    nanos: u32::MAX,
                })
            }),
            "restart_delay",
        ),
    ];

    for (label, mutate, expected_substring) in cases {
        let mut wire = base_wire_spec();
        mutate(&mut wire);
        let envelope = WireEnvelope {
            schema: SCHEMA,
            version: "0.1.0".to_string(),
            spec: wire.into(),
        };
        let err = decode(&encode_wire_envelope(&envelope)).unwrap_err();
        assert!(matches!(err, Error::Invalid { .. }), "case `{label}`: {err:?}");
        let message = err.to_string();
        assert!(
            message.contains(expected_substring),
            "case `{label}`: error `{message}` should mention `{expected_substring}`"
        );
    }
}

#[skuld::test]
fn decode_reports_a_field_defect_before_a_bad_restart_delay() {
    let mut wire = base_wire_spec();
    wire.name = "bad
name"
        .to_string();
    wire.restart_delay = Some(WireDuration {
        secs: 1,
        nanos: 2_000_000_000,
    });
    let envelope = WireEnvelope {
        schema: SCHEMA,
        version: "0.1.0".to_string(),
        spec: wire.into(),
    };
    let message = decode(&encode_wire_envelope(&envelope)).unwrap_err().to_string();
    assert!(message.contains("field `name`"), "{message}");
}

#[skuld::test]
fn decode_rejects_an_empty_user_name() {
    // A tampered blob carrying an empty `user.name` must not decode into
    // a spec whose backend generators would emit an empty `User=`/
    // `UserName`/`lpServiceStartName` and silently run as the platform's
    // superuser.
    let mut wire = base_wire_spec();
    wire.user = WireUser::Name { name: String::new() };
    let envelope = WireEnvelope {
        schema: SCHEMA,
        version: "0.1.0".to_string(),
        spec: wire.into(),
    };
    let err = decode(&encode_wire_envelope(&envelope)).expect_err("an empty user.name must be rejected");
    let message = err.to_string();
    assert!(message.contains("user.name"), "error should name the field: {message}");
    assert!(message.contains("empty"), "error should say why: {message}");
}

#[skuld::test]
fn decode_rejects_a_whitespace_only_user_name() {
    // Mirrors `decode_rejects_an_empty_user_name`: a tampered blob carrying
    // a whitespace-only `user.name` is exactly as dangerous as an empty
    // one (see `reject_blank`'s doc comment), so it must not decode
    // cleanly either.
    let mut wire = base_wire_spec();
    wire.user = WireUser::Name { name: "  ".to_string() };
    let envelope = WireEnvelope {
        schema: SCHEMA,
        version: "0.1.0".to_string(),
        spec: wire.into(),
    };
    let err = decode(&encode_wire_envelope(&envelope)).expect_err("a whitespace-only user.name must be rejected");
    let message = err.to_string();
    assert!(message.contains("user.name"), "error should name the field: {message}");
    assert!(message.contains("empty"), "error should say why: {message}");
}

#[skuld::test]
fn decode_rejects_a_whitespace_only_user_id() {
    let mut wire = base_wire_spec();
    wire.user = WireUser::Sid { sid: "  ".to_string() };
    let envelope = WireEnvelope {
        schema: SCHEMA,
        version: "0.1.0".to_string(),
        spec: wire.into(),
    };
    let err = decode(&encode_wire_envelope(&envelope)).expect_err("a whitespace-only user.id must be rejected");
    let message = err.to_string();
    assert!(message.contains("user.id"), "error should name the field: {message}");
    assert!(message.contains("empty"), "error should say why: {message}");
}

#[skuld::test]
fn decode_rejects_an_empty_command_executable() {
    let mut wire = base_wire_spec();
    wire.command = vec![String::new()];
    let envelope = WireEnvelope {
        schema: SCHEMA,
        version: "0.1.0".to_string(),
        spec: wire.into(),
    };
    let err = decode(&encode_wire_envelope(&envelope)).expect_err("an empty command[0] must be rejected");
    let message = err.to_string();
    assert!(message.contains("command"), "error should name the field: {message}");
    assert!(message.contains("empty"), "error should say why: {message}");
}

#[skuld::test]
fn decode_rejects_malformed_base64() {
    let err = decode("not valid base64 !!!").unwrap_err();
    assert!(matches!(err, Error::Blob { .. }), "expected Error::Blob, got {err:?}");
    assert_eq!(err.to_string(), "goetia's metadata cannot be used: invalid base64");
    assert!(
        std::error::Error::source(&err).is_some(),
        "the decoder's error is the source"
    );
    assert!(
        err.report()
            .to_string()
            .starts_with("goetia's metadata cannot be used: invalid base64: "),
        "{}",
        err.report()
    );
}

#[skuld::test]
fn decode_rejects_malformed_json() {
    let encoded = BASE64.encode(b"not json");
    let err = decode(&encoded).unwrap_err();
    assert!(matches!(err, Error::Blob { .. }), "expected Error::Blob, got {err:?}");
    assert_eq!(err.to_string(), "goetia's metadata cannot be used: invalid blob JSON");
    assert!(
        err.report()
            .to_string()
            .starts_with("goetia's metadata cannot be used: invalid blob JSON: "),
        "{}",
        err.report()
    );
}

// Sortedness checker ==================================================================================================
//
// Deliberately does not use `serde_json::Value`: that type's default
// `Map` is `BTreeMap`-backed, so re-parsing into it would force-sort on
// read regardless of the actual byte order `encode` produced, proving
// nothing. `OrderedValue` instead collects each JSON object's members
// into a plain `Vec` in the exact order `serde_json`'s streaming parser
// visits them — which always matches the source text, independent of any
// crate's map-ordering feature flags — so this test inspects the real
// wire bytes.

enum OrderedValue {
    Object(Vec<(String, OrderedValue)>),
    Array(Vec<OrderedValue>),
    Other,
}

impl<'de> Deserialize<'de> for OrderedValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(OrderedValueVisitor)
    }
}

struct OrderedValueVisitor;

impl<'de> Visitor<'de> for OrderedValueVisitor {
    type Value = OrderedValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_map<A>(self, mut map: A) -> Result<OrderedValue, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut entries = Vec::new();
        while let Some((k, v)) = map.next_entry::<String, OrderedValue>()? {
            entries.push((k, v));
        }
        Ok(OrderedValue::Object(entries))
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<OrderedValue, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::new();
        while let Some(v) = seq.next_element::<OrderedValue>()? {
            items.push(v);
        }
        Ok(OrderedValue::Array(items))
    }

    fn visit_bool<E>(self, _v: bool) -> Result<OrderedValue, E> {
        Ok(OrderedValue::Other)
    }
    fn visit_i64<E>(self, _v: i64) -> Result<OrderedValue, E> {
        Ok(OrderedValue::Other)
    }
    fn visit_u64<E>(self, _v: u64) -> Result<OrderedValue, E> {
        Ok(OrderedValue::Other)
    }
    fn visit_f64<E>(self, _v: f64) -> Result<OrderedValue, E> {
        Ok(OrderedValue::Other)
    }
    fn visit_str<E>(self, _v: &str) -> Result<OrderedValue, E> {
        Ok(OrderedValue::Other)
    }
    fn visit_string<E>(self, _v: String) -> Result<OrderedValue, E> {
        Ok(OrderedValue::Other)
    }
    fn visit_unit<E>(self) -> Result<OrderedValue, E> {
        Ok(OrderedValue::Other)
    }
    fn visit_none<E>(self) -> Result<OrderedValue, E> {
        Ok(OrderedValue::Other)
    }
    fn visit_some<D>(self, deserializer: D) -> Result<OrderedValue, D::Error>
    where
        D: Deserializer<'de>,
    {
        OrderedValue::deserialize(deserializer)
    }
}

fn assert_object_keys_sorted(value: &OrderedValue) {
    match value {
        OrderedValue::Object(entries) => {
            let keys: Vec<&str> = entries.iter().map(|(k, _)| k.as_str()).collect();
            let mut sorted = keys.clone();
            sorted.sort();
            assert_eq!(
                keys, sorted,
                "object keys must appear in sorted order in the wire bytes"
            );
            for (_, v) in entries {
                assert_object_keys_sorted(v);
            }
        }
        OrderedValue::Array(items) => {
            for item in items {
                assert_object_keys_sorted(item);
            }
        }
        OrderedValue::Other => {}
    }
}

// Stop action =========================================================================================================

fn with_stop_action(spec: DaemonSpec, stop_action: StopAction) -> DaemonSpec {
    match spec {
        DaemonSpec::Service(service) => {
            let mut fields = service.into_fields();
            fields.stop_action = stop_action;
            ServiceSpec::new(fields).map(DaemonSpec::from).unwrap()
        }
        DaemonSpec::Task(task) => {
            let mut fields = task.into_fields();
            fields.stop_action = stop_action;
            TaskSpec::new(fields).map(DaemonSpec::from).unwrap()
        }
    }
}

fn spec_object(encoded: &str) -> Value {
    let value: Value = serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap();
    value["spec"].clone()
}

#[skuld::test]
fn every_stop_action_round_trips_for_a_service_and_a_task() {
    let actions = [
        StopAction::default(),
        StopAction {
            send_signal: StopSignal::Quit,
            timeout: Some(Duration::from_secs(1)),
        },
        StopAction {
            send_signal: StopSignal::Interrupt,
            timeout: None,
        },
        StopAction {
            send_signal: StopSignal::Kill,
            timeout: None,
        },
        StopAction {
            send_signal: "sigusr1".parse::<StopSignal>().unwrap(),
            timeout: Some(Duration::from_secs(86_400)),
        },
        StopAction {
            send_signal: "SIGRTMAX-3".parse::<StopSignal>().unwrap(),
            timeout: Some(Duration::from_secs(90)),
        },
        StopAction {
            send_signal: StopSignal::CtrlBreak,
            timeout: Some(Duration::from_secs(5)),
        },
        StopAction {
            send_signal: StopSignal::WmClose,
            timeout: None,
        },
    ];
    for stop_action in actions {
        for base in [minimal_spec(), task_with(Some("30 3 * * *"))] {
            let spec = with_stop_action(base, stop_action);
            let blob = decode(&encode(&spec)).unwrap_or_else(|e| panic!("{stop_action:?}: {e}"));
            assert_eq!(blob.spec, spec, "{stop_action:?}");
        }
    }
}

#[skuld::test]
fn the_stop_action_is_written_as_a_signal_name_and_whole_seconds() {
    let quit = with_stop_action(
        minimal_spec(),
        StopAction {
            send_signal: StopSignal::Quit,
            timeout: Some(Duration::from_secs(45)),
        },
    );
    assert_eq!(
        spec_object(&encode(&quit))["stop_action"],
        serde_json::json!({"send_signal": "quit", "timeout_secs": 45})
    );
    // No timeout is a `null`, written, so an older reader's default cannot be mistaken for it.
    let patient = with_stop_action(
        task_with(None),
        StopAction {
            send_signal: "sigusr1".parse::<StopSignal>().unwrap(),
            timeout: None,
        },
    );
    assert_eq!(
        spec_object(&encode(&patient))["stop_action"],
        serde_json::json!({"send_signal": "SIGUSR1", "timeout_secs": null})
    );
    assert_eq!(
        spec_object(&encode(&minimal_spec()))["stop_action"],
        serde_json::json!({"send_signal": "terminate", "timeout_secs": 30})
    );
}

#[skuld::test]
fn a_blob_written_before_stop_action_reads_as_the_default() {
    for spec in [minimal_spec(), task_with(Some("30 3 * * *"))] {
        let mut value: Value = serde_json::from_slice(&BASE64.decode(encode(&spec)).unwrap()).unwrap();
        value["schema"] = Value::from(1);
        assert!(value["spec"].as_object_mut().unwrap().remove("stop_action").is_some());
        let old = BASE64.encode(serde_json::to_vec(&value).unwrap());

        let blob = decode(&old).expect("a blob of schema 1 has no `stop_action`, and is not a damaged one");

        assert_eq!(blob.spec, spec);
        assert_eq!(blob.schema, 1);
    }
}

#[skuld::test]
fn a_blob_whose_stop_action_no_manifest_could_write_is_invalid() {
    let cases: [(&str, Value); 6] = [
        (
            "an unknown signal",
            serde_json::json!({"send_signal": "sigterrm", "timeout_secs": 30}),
        ),
        (
            "a signal in the wrong case",
            serde_json::json!({"send_signal": "Terminate", "timeout_secs": 30}),
        ),
        (
            "a zero timeout",
            serde_json::json!({"send_signal": "terminate", "timeout_secs": 0}),
        ),
        (
            "a timeout over a day",
            serde_json::json!({"send_signal": "terminate", "timeout_secs": 86_401}),
        ),
        (
            "a timeout beside kill",
            serde_json::json!({"send_signal": "kill", "timeout_secs": 5}),
        ),
        (
            "an unwritable signal",
            serde_json::json!({"send_signal": "", "timeout_secs": null}),
        ),
    ];
    for (what, stop_action) in cases {
        let encoded = tampered(&encode(&minimal_spec()), |object| {
            object.insert("stop_action".to_string(), stop_action.clone());
        });
        let err = decode(&encoded).expect_err(what);
        assert!(matches!(err, Error::Invalid { .. }), "{what}: {err:?}");
    }
}

#[skuld::test]
fn a_blob_with_a_malformed_stop_action_member_is_refused() {
    for stop_action in [
        serde_json::json!({"send_signal": "terminate", "timeout_secs": 30, "extra": 1}),
        serde_json::json!({"send_signal": 15, "timeout_secs": 30}),
        serde_json::json!({"send_signal": "terminate", "timeout_secs": "30s"}),
        serde_json::json!("terminate"),
    ] {
        let encoded = tampered(&encode(&minimal_spec()), |object| {
            object.insert("stop_action".to_string(), stop_action.clone());
        });
        let err = decode(&encoded).expect_err(&stop_action.to_string());
        assert!(matches!(err, Error::Blob { .. }), "{stop_action}: {err:?}");
    }
}
