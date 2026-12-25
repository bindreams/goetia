use super::*;
use crate::spec::test_support::abs;
use crate::spec::test_support::program;
use crate::spec::{
    Builtin, DaemonFields, DaemonSpec, MAX_SC_ACTION_DELAY, ServiceFields, ServiceSpec, StopAction, StopSignal,
};
use crate::testing::{base_fields, service_fields};

// Fixtures ============================================================================================================

fn managed_spec() -> DaemonSpec {
    ServiceSpec::new({
        let base = base_fields(
            "frpc",
            vec![program("frpc-agent"), "-c".to_string(), "frpc.toml".to_string()],
        );
        ServiceFields {
            common: DaemonFields {
                name: "FRP tunnel client".to_string(),
                ..base.common
            },
            restart: Restart::OnFailure,
            restart_delay: Some(Duration::from_secs(5)),
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap()
}

fn simple_spec() -> DaemonSpec {
    ServiceSpec::new({
        let base = base_fields(
            "frpc",
            vec![program("frpc-agent"), "-c".to_string(), "frpc.toml".to_string()],
        );
        ServiceFields {
            common: DaemonFields {
                name: "FRP tunnel client".to_string(),
                ..base.common
            },
            restart: Restart::OnFailure,
            protocol: Protocol::Plain,
            ..base
        }
    })
    .map(DaemonSpec::from)
    .unwrap()
}

fn identity() -> Identity {
    Identity {
        user: "svc-frpc".to_string(),
    }
}

fn shim_path() -> PathBuf {
    abs("Program Files/Goetia/goetia-shim.exe")
}

fn host() -> HostCommand {
    host_at(shim_path())
}

fn host_at(exe: impl Into<PathBuf>) -> HostCommand {
    HostCommand {
        exe: exe.into(),
        args: vec!["--service-host".to_string()],
    }
}

fn build(spec: &DaemonSpec) -> ScmRegistration {
    registration(spec, &identity(), &|| Ok(host())).unwrap()
}

/// The service registration of `spec`: the generators return either kind, and every spec built in
/// this file is a service (tasks are tested in `task_xml_tests.rs`). These shadow theirs.
fn registration(
    spec: &DaemonSpec,
    id: &Identity,
    host: &dyn Fn() -> Result<HostCommand, Error>,
) -> Result<ScmRegistration, Error> {
    service(super::registration(spec, id, host)?)
}

fn install_registration(
    spec: &DaemonSpec,
    id: &Identity,
    host: &dyn Fn() -> Result<HostCommand, Error>,
) -> Result<ScmRegistration, Error> {
    service(super::install_registration(spec, id, host)?)
}

fn service(definition: WindowsDefinition) -> Result<ScmRegistration, Error> {
    match definition {
        WindowsDefinition::Service(registration) => Ok(registration),
        WindowsDefinition::Task(_) => panic!("a service spec registers as a service"),
    }
}

/// The `host` argument of a service that has no host: asking for one is a failure.
fn no_host() -> Result<HostCommand, Error> {
    panic!("a managed service never asks for a host")
}

// executable/arguments per Kind =======================================================================================

#[skuld::test]
fn simple_kind_executable_is_shim() {
    let spec = simple_spec();
    let reg = build(&spec);

    assert_eq!(reg.executable, shim_path());
    assert_eq!(
        reg.arguments,
        host().args,
        "the host's arguments, verbatim: no id is appended"
    );
    assert!(
        !reg.arguments.contains(&spec.common().command[0]),
        "the spec's own command must not appear in arguments: {:?}",
        reg.arguments
    );
}

#[skuld::test]
fn a_plain_services_registration_text_is_pinned() {
    let spec = simple_spec();
    let expected = format!(
        "Name: frpc\n\
         DisplayName: \"FRP tunnel client\"\n\
         Account: \"LocalSystem\"\n\
         Executable: {exe:?}\n\
         Arguments:\n  - \"--service-host\"\n\
         FailureActions:\n  Delay: 1s\n  ResetPeriod: 1day\n  OnNonCrashFailures: true\n\
         PreshutdownTimeout: 40s\n\
         Environment:\n\
         Parameters:\n  Marker: \"goetia\"\n  Schema: \"2\"\n  Spec: {spec_text:?}\n  Version: {version:?}\n",
        exe = shim_path(),
        spec_text = blob::encode(&spec),
        version = crate::version(),
    );
    assert_eq!(
        registration(&spec, &identity(), &|| Ok(host())).unwrap().to_string(),
        expected
    );
    assert_eq!(
        install_registration(&spec, &identity(), &|| Ok(host()))
            .unwrap()
            .to_string(),
        expected
    );
}

#[skuld::test]
fn native_registration_never_asks_for_a_host() {
    let spec = managed_spec();
    registration(&spec, &identity(), &no_host).unwrap();
    install_registration(&spec, &identity(), &no_host).unwrap();
}

#[skuld::test]
fn plain_install_registration_asks_for_the_host_once() {
    let asked = std::cell::Cell::new(0);
    install_registration(&simple_spec(), &identity(), &|| {
        asked.set(asked.get() + 1);
        Ok(host())
    })
    .unwrap();
    assert_eq!(asked.get(), 1, "the check and the registration share one host");
}

#[skuld::test]
fn plain_registration_reports_the_hosts_error() {
    let err = registration(&simple_spec(), &identity(), &|| Err(Error::NoShimProvider))
        .expect_err("a simple service needs a host");
    assert!(matches!(err, Error::NoShimProvider), "{err:?}");
}

#[skuld::test]
fn managed_kind_ignores_the_host() {
    let spec = managed_spec();
    assert_eq!(
        registration(&spec, &identity(), &no_host).unwrap().to_string(),
        registration(&spec, &identity(), &|| Ok(host())).unwrap().to_string()
    );
}

#[skuld::test]
fn managed_kind_executable_is_own_command() {
    let spec = managed_spec();
    let reg = build(&spec);

    assert_eq!(reg.executable, PathBuf::from(&spec.common().command[0]));
    assert_eq!(reg.arguments, spec.common().command[1..].to_vec());
}

// Environment =========================================================================================================

#[skuld::test]
fn managed_kind_renders_its_environment_lines() {
    let mut spec = service_fields(managed_spec());
    spec.common.env.insert("B".to_string(), "2".to_string());
    spec.common.env.insert("A".to_string(), "1".to_string());
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let reg = build(&spec);

    assert_eq!(reg.environment, ["A=1", "B=2"]);
    assert!(
        reg.to_string().contains("Environment:\n  \"A=1\"\n  \"B=2\"\n"),
        "the compared text must show each line:\n{reg}",
    );
}

#[skuld::test]
fn simple_kind_renders_no_environment() {
    // SCM applies `Environment` to the shim, not the daemon (the shim applies `spec.env` itself), so
    // the registration carries none for `Protocol::Plain`.
    let mut spec = service_fields(simple_spec());
    spec.common.env.insert("A".to_string(), "1".to_string());
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let reg = build(&spec);

    assert!(reg.environment.is_empty(), "{:?}", reg.environment);
    assert!(
        reg.to_string().contains("Environment:\nParameters:\n"),
        "an empty environment renders as a bare header:\n{reg}",
    );
}

#[skuld::test]
fn format_environment_lines_is_key_equals_value_per_entry() {
    let mut env = BTreeMap::new();
    env.insert("B".to_string(), "2".to_string());
    env.insert("A".to_string(), "1".to_string());
    // `BTreeMap` iterates key-sorted, so the lines come out deterministically
    // ordered regardless of insertion order.
    assert_eq!(
        format_environment_lines(&env),
        vec!["A=1".to_string(), "B=2".to_string()]
    );
}

#[skuld::test]
fn format_environment_lines_is_empty_for_empty_env() {
    assert!(format_environment_lines(&BTreeMap::new()).is_empty());
}

#[skuld::test]
fn format_environment_lines_preserves_equals_signs_in_the_value() {
    let mut env = BTreeMap::new();
    env.insert("URL".to_string(), "http://x/a=b".to_string());
    assert_eq!(format_environment_lines(&env), vec!["URL=http://x/a=b".to_string()]);
}

// Account =============================================================================================================

#[skuld::test]
fn root_user_maps_to_local_system() {
    let mut spec = service_fields(managed_spec());
    spec.common.user = User::Root;
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let reg = build(&spec);

    assert_eq!(reg.account, None, "User::Root must map to None (LocalSystem)");
}

#[skuld::test]
fn named_user_account_uses_resolved_identity() {
    let mut spec = service_fields(managed_spec());
    spec.common.user = User::Name("bindreams".to_string());
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let id = identity();
    let reg = registration(&spec, &id, &|| Ok(host())).unwrap();

    assert_eq!(
        reg.account,
        Some(id.user.clone()),
        "a non-root user must use the pre-resolved Identity, not re-derive one"
    );
}

// `canonical_account` / `account_needs_password` ======================================================================

#[skuld::test]
fn local_service_canonicalizes_to_the_nt_authority_form() {
    assert_eq!(
        canonical_account("LocalService"),
        Some(r"NT AUTHORITY\LocalService".to_string())
    );
}

#[skuld::test]
fn network_service_canonicalizes_to_the_nt_authority_form() {
    assert_eq!(
        canonical_account("NetworkService"),
        Some(r"NT AUTHORITY\NetworkService".to_string())
    );
}

#[skuld::test]
fn spaced_builtin_spellings_canonicalize() {
    // What `LookupAccountSidW` actually produces for S-1-5-19/S-1-5-20.
    assert_eq!(
        canonical_account(r"NT AUTHORITY\LOCAL SERVICE"),
        canonical_account("LocalService")
    );
    assert_eq!(
        canonical_account(r"NT AUTHORITY\NETWORK SERVICE"),
        canonical_account("NetworkService")
    );
}

#[skuld::test]
fn an_already_qualified_builtin_is_left_in_canonical_form() {
    assert_eq!(
        canonical_account(r"NT AUTHORITY\LocalService"),
        Some(r"NT AUTHORITY\LocalService".to_string()),
        "canonicalisation must be idempotent"
    );
}

#[skuld::test]
fn local_system_spellings_resolve_to_the_default_account() {
    for spelling in ["LocalSystem", "SYSTEM", r"NT AUTHORITY\SYSTEM", ""] {
        assert_eq!(
            canonical_account(spelling),
            None,
            "`{spelling}` should map to the default account"
        );
    }
}

#[skuld::test]
fn an_unprefixed_account_named_like_a_builtin_is_left_alone() {
    assert_eq!(canonical_account("Local Service"), Some("Local Service".to_string()));
}

#[skuld::test]
fn an_ordinary_account_name_is_left_alone() {
    assert_eq!(canonical_account("bindreams"), Some("bindreams".to_string()));
}

#[skuld::test]
fn an_nt_service_account_is_left_alone() {
    assert_eq!(
        canonical_account(r"NT SERVICE\frpc"),
        Some(r"NT SERVICE\frpc".to_string())
    );
}

#[skuld::test]
fn a_localised_builtin_name_is_not_folded() {
    // German Windows' `LookupAccountSidW` spelling of S-1-5-19. The name
    // fold cannot be localisation-proof (see the module doc comment on
    // `windows_builtin`) — this pins that the gap is left as an ordinary
    // account name rather than silently mishandled.
    let localised = r"NT-AUTORITÄT\LOKALER DIENST";
    assert_eq!(canonical_account(localised), Some(localised.to_string()));
}

#[skuld::test]
fn every_canonical_builtin_needs_no_password() {
    for spelling in [
        "LocalSystem",
        "LocalService",
        "NetworkService",
        r"NT AUTHORITY\LocalService",
        r"NT AUTHORITY\NetworkService",
        r"NT AUTHORITY\LOCAL SERVICE",
        r"NT AUTHORITY\NETWORK SERVICE",
    ] {
        let account = canonical_account(spelling);
        assert!(
            !account_needs_password(account.as_deref()),
            "`{spelling}` canonicalizes to {account:?}, which must not need a password"
        );
    }
}

#[skuld::test]
fn registration_canonicalizes_a_builtin_account() {
    let mut spec = service_fields(managed_spec());
    spec.common.user = User::Name("LocalService".to_string());
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let id = Identity {
        user: "LocalService".to_string(),
    };
    let reg = registration(&spec, &id, &|| Ok(host())).unwrap();

    assert_eq!(reg.account, Some(r"NT AUTHORITY\LocalService".to_string()));
}

#[skuld::test]
fn registration_for_root_uses_the_default_account_with_an_empty_identity() {
    let mut spec = service_fields(managed_spec());
    spec.common.user = User::Root;
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    // The value `identity::resolve` actually returns for `User::Root`, not
    // a hand-written non-empty one — `root_user_maps_to_local_system`
    // (above) uses `identity()`'s non-empty fixture and so cannot catch
    // the empty-string path an unguarded `canonical_account` would map to
    // `Some("")` (see `windows_builtin("")`'s doc comment).
    let id = Identity { user: String::new() };
    let reg = registration(&spec, &id, &|| Ok(host())).unwrap();

    assert_eq!(reg.account, None);
}

/// The recognition half (`windows_builtin`, in `spec`) and the spelling
/// half (`canonical_account`, here) are two modules reading one table —
/// this is every row of it, written out. The expected values are literals
/// rather than expressions over `windows_builtin`: `canonical_account` *is*
/// `windows_builtin(x).map(Builtin::canonical)` with a verbatim fallback,
/// so any assertion phrased in terms of that composition holds even when
/// the table is empty, and would pass with `windows_builtin` stubbed to
/// `None` — which is what an earlier version of this test did.
#[skuld::test]
fn canonical_account_maps_every_table_row_to_its_createservicew_spelling() {
    for (spelling, recognised, canonical) in [
        ("", Some(Builtin::LocalSystem), None),
        ("localsystem", Some(Builtin::LocalSystem), None),
        ("system", Some(Builtin::LocalSystem), None),
        (r"nt authority\system", Some(Builtin::LocalSystem), None),
        (r"NT AUTHORITY\LocalSystem", Some(Builtin::LocalSystem), None),
        (
            "localservice",
            Some(Builtin::LocalService),
            Some(r"NT AUTHORITY\LocalService"),
        ),
        // Idempotent: canonicalising the canonical spelling is a no-op.
        (
            r"NT AUTHORITY\LocalService",
            Some(Builtin::LocalService),
            Some(r"NT AUTHORITY\LocalService"),
        ),
        (
            r"NT AUTHORITY\LOCAL SERVICE",
            Some(Builtin::LocalService),
            Some(r"NT AUTHORITY\LocalService"),
        ),
        (
            "networkservice",
            Some(Builtin::NetworkService),
            Some(r"NT AUTHORITY\NetworkService"),
        ),
        (
            r"NT AUTHORITY\NetworkService",
            Some(Builtin::NetworkService),
            Some(r"NT AUTHORITY\NetworkService"),
        ),
        (
            r"NT AUTHORITY\NETWORK SERVICE",
            Some(Builtin::NetworkService),
            Some(r"NT AUTHORITY\NetworkService"),
        ),
        (r"NT SERVICE\frpc", None, Some(r"NT SERVICE\frpc")),
    ] {
        assert_eq!(windows_builtin(spelling), recognised, "recognising `{spelling}`");
        assert_eq!(
            canonical_account(spelling),
            canonical.map(str::to_string),
            "canonicalising `{spelling}`"
        );
    }
}

#[skuld::test]
fn account_needs_password_is_false_for_builtin_and_virtual_accounts() {
    for account in [
        "LocalSystem",
        "LocalService",
        "NetworkService",
        r"NT AUTHORITY\LocalService",
        r"NT AUTHORITY\NetworkService",
        r"NT AUTHORITY\SYSTEM",
        r"NT AUTHORITY\LOCAL SERVICE",
        r"NT AUTHORITY\NETWORK SERVICE",
        r"NT SERVICE\my-daemon",
        // Case-insensitive.
        "localsystem",
        r"nt service\my-daemon",
    ] {
        assert!(
            !account_needs_password(Some(account)),
            "{account} should not need a password"
        );
    }
    assert!(
        !account_needs_password(None),
        "None (LocalSystem) should not need a password"
    );
}

#[skuld::test]
fn account_needs_password_is_true_for_a_real_account() {
    for account in [r".\svc-account", "svc-account", r"CORP\svc-account"] {
        assert!(
            account_needs_password(Some(account)),
            "{account} should need a password"
        );
    }
}

#[skuld::test]
fn a_virtual_account_names_its_service_in_any_case_and_no_other_account_does() {
    assert_eq!(virtual_service_name(r"NT SERVICE\my-daemon"), Some("my-daemon"));
    assert_eq!(virtual_service_name(r"nt service\My-Daemon"), Some("My-Daemon"));
    for account in [
        r"NT AUTHORITY\SYSTEM",
        "svc-account",
        "NT SERVICE",
        "NT SERVICE/x",
        "",
        "éééééé",
    ] {
        assert_eq!(virtual_service_name(account), None, "{account:?}");
    }
}

// argv escaping and round trip ========================================================================================
//
// `registration` stores `executable`/`arguments` unquoted; `windows-service`
// escapes them itself when building `lpBinaryPathName`, and on readback SCM
// gives back one opaque command-line string that has to be split with
// `CommandLineToArgvW` rules to recover an argv. This is validated with a
// hand-written encoder/decoder pair rather than a dependency on the
// `windows-service`/`windows-sys` crates (both Windows-only, so a real
// dependency would stop this module's tests running on Linux/macOS) — see
// the module doc comment for why that's the deliberate choice here. The
// decoder is additionally checked against the real Win32 API on Windows
// (`windows_style_split_matches_real_command_line_to_argv_w`), because a
// hand-rolled model that is only ever compared against itself certifies
// nothing about the real API it claims to describe.

/// Mirrors `windows-service::shell_escape::escape` (private to that crate,
/// so reimplemented rather than depended on): quote-wrap an argument if
/// it's empty or contains a quote/space/tab/newline/vtab, doubling any
/// backslash run that immediately precedes a quote character (including
/// one this function itself appends at the end) so the quote can't be
/// swallowed by the backslashes ahead of it.
fn windows_style_escape(s: &str) -> String {
    if !s.is_empty() && !s.chars().any(|c| WRITER_QUOTE_TRIGGERS.iter().any(|(t, _)| *t == c)) {
        return s.to_string();
    }

    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');

    let mut i = 0;
    loop {
        let start = i;
        while i < chars.len() && chars[i] == '\\' {
            i += 1;
        }
        let num_slashes = i - start;
        if i < chars.len() && chars[i] == '"' {
            out.push_str(&"\\".repeat(num_slashes * 2 + 1));
            out.push('"');
            i += 1;
        } else if i < chars.len() {
            out.push_str(&"\\".repeat(num_slashes));
            out.push(chars[i]);
            i += 1;
        } else {
            out.push_str(&"\\".repeat(num_slashes * 2));
            break;
        }
    }

    out.push('"');
    out
}

/// Build a command line from `executable` + `arguments` exactly the way
/// `windows-service`'s `RawServiceInfo::new` does: escape each element with
/// the same algorithm — `argv[0]` included — then join with single spaces.
fn windows_style_command_line(executable: &str, arguments: &[&str]) -> String {
    let mut parts = vec![windows_style_escape(executable)];
    parts.extend(arguments.iter().map(|a| windows_style_escape(a)));
    parts.join(" ")
}

/// A `CommandLineToArgvW`-equivalent splitter. Real `CommandLineToArgvW`
/// parses `argv[0]` (the program name) under different rules than every
/// later argument — see `parse_argv0` — which is the source of the
/// `argv[0]`-corruption finding this module's doc comment documents; this
/// split is only faithful to the real API *because* it special-cases the
/// first token, confirmed against the real API by
/// `windows_style_split_matches_real_command_line_to_argv_w`.
fn windows_style_split(cmdline: &str) -> Vec<String> {
    let chars: Vec<char> = cmdline.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut args = Vec::new();

    while i < n && matches!(chars[i], ' ' | '\t') {
        i += 1;
    }
    if i >= n {
        return args;
    }
    args.push(parse_argv0(&chars, &mut i));

    loop {
        while i < n && matches!(chars[i], ' ' | '\t') {
            i += 1;
        }
        if i >= n {
            break;
        }
        args.push(parse_arg(&chars, &mut i));
    }

    args
}

/// Parses the program-name token (`argv[0]`) under the special rule real
/// `CommandLineToArgvW` applies only to it: a backslash is always literal
/// here — never counted or doubled the way `parse_arg` treats one — and a
/// `"` is a pure, uncounted toggle of "in quotes" mode. This is not
/// documented on the current MSDN page for `CommandLineToArgvW` (which
/// describes only the `parse_arg` rule, as if it applied uniformly);
/// confirmed empirically against the real API by
/// `windows_style_split_matches_real_command_line_to_argv_w`. Getting this
/// wrong — applying `parse_arg`'s rule to `argv[0]` too — is exactly the bug
/// this function exists to not have: it silently "corrects" a trailing
/// backslash that the real API does not correct, certifying a round trip
/// that does not hold.
fn parse_argv0(chars: &[char], i: &mut usize) -> String {
    let n = chars.len();
    let mut arg = String::new();
    let mut in_quotes = false;
    while *i < n {
        if !in_quotes && matches!(chars[*i], ' ' | '\t') {
            break;
        }
        match chars[*i] {
            '"' => {
                in_quotes = !in_quotes;
                *i += 1;
            }
            c => {
                arg.push(c);
                *i += 1;
            }
        }
    }
    arg
}

/// Parses one of argv[1..] under the rule Microsoft documents for
/// `CommandLineToArgvW`: outside a quoted region, whitespace delimits
/// arguments; a run of `n` backslashes followed by a `"` yields `n / 2`
/// literal backslashes, then either toggles "in quotes" mode (`n` even —
/// the quote is a delimiter, not part of the argument) or contributes one
/// literal `"` to the argument (`n` odd); a backslash run not followed by
/// a `"` is always literal.
fn parse_arg(chars: &[char], i: &mut usize) -> String {
    let n = chars.len();
    let mut arg = String::new();
    let mut in_quotes = false;
    while *i < n {
        if !in_quotes && matches!(chars[*i], ' ' | '\t') {
            break;
        }
        match chars[*i] {
            '\\' => {
                let start = *i;
                while *i < n && chars[*i] == '\\' {
                    *i += 1;
                }
                let num_slashes = *i - start;
                if *i < n && chars[*i] == '"' {
                    arg.push_str(&"\\".repeat(num_slashes / 2));
                    if num_slashes % 2 == 1 {
                        arg.push('"');
                    } else {
                        in_quotes = !in_quotes;
                    }
                    *i += 1;
                } else {
                    arg.push_str(&"\\".repeat(num_slashes));
                }
            }
            '"' => {
                in_quotes = !in_quotes;
                *i += 1;
            }
            c => {
                arg.push(c);
                *i += 1;
            }
        }
    }
    arg
}

#[skuld::test]
fn argv_round_trips_through_command_line_argv_w() {
    let cases: Vec<(&str, &str, &[&str])> = vec![
        ("no special characters", "frpc", &["-c", "frpc.toml"]),
        (
            "space in an argument, executable also has a space but no trailing backslash",
            r"C:\Program Files\frp\frpc.exe",
            &["-c", r"C:\Program Files\frp\frpc.toml"],
        ),
        ("embedded quote, no space", "frpc", &[r#"--features="default""#]),
        ("embedded quote and space", "frpc", &[r#"--name="quoted value""#]),
        // The classic CommandLineToArgvW trap: a trailing backslash on an
        // argument that also needs quoting (because it contains a space)
        // must be doubled ahead of the closing quote, or the backslash
        // would escape that quote instead of terminating the argument.
        // This round-trips correctly because arguments (unlike argv[0] —
        // see `executable_trailing_backslash_does_not_round_trip_through_argv0`)
        // use the counted backslash rule on both the write and read side.
        ("trailing backslash on an argument", "frpc", &[r"C:\output dir\"]),
        // A trailing backslash with no adjacent quote (no space in the
        // string) needs no escaping at all, so it round-trips whether it's
        // the executable or an argument — included to show the doubling
        // above is conditional on quoting, not unconditional.
        ("unquoted trailing backslash argument", "frpc", &[r"trailing\\"]),
        (
            "unquoted trailing backslash executable",
            r"C:\no\spaces\here\",
            &["arg"],
        ),
        ("empty argument", "frpc", &[""]),
    ];

    for (label, executable, arguments) in cases {
        let cmdline = windows_style_command_line(executable, arguments);
        let mut expected = vec![executable.to_string()];
        expected.extend(arguments.iter().map(|a| a.to_string()));

        let recovered = windows_style_split(&cmdline);
        assert_eq!(
            recovered, expected,
            "case `{label}`: round trip through {cmdline:?} did not recover the original argv"
        );
    }
}

#[skuld::test]
fn executable_trailing_backslash_does_not_round_trip_through_argv0() {
    // A documented, real, residual limitation — not silently dropped
    // coverage. Unlike every later argument, real CommandLineToArgvW
    // parses argv[0] with backslashes always literal, never halved back
    // down the way `parse_arg`'s counted rule (which `windows-service`'s
    // escaping assumes will apply symmetrically on read) requires. So an
    // `executable` that needs quoting (a space) *and* ends in a backslash
    // is not recoverable from `lpBinaryPathName` as written: the doubled
    // trailing backslash `windows-service` writes to protect its closing
    // quote is read back as two literal backslashes, not undone to one.
    // See the module doc comment.
    let executable = r"C:\some\directory with\spaces\";
    let cmdline = windows_style_command_line(executable, &["argument2"]);
    let recovered = windows_style_split(&cmdline);

    assert_ne!(
        recovered[0], executable,
        "if this now passes, either windows-service's escaping or the real argv[0] rule changed — \
         re-verify against the real API (see `windows_style_split_matches_real_command_line_to_argv_w`) \
         before deleting this test"
    );
    assert_eq!(
        recovered[0],
        format!("{executable}\\"),
        "the doubled trailing backslash written to protect the closing quote is read back literally, \
         not halved"
    );
}

/// The real `CommandLineToArgvW`, through the production splitter, as the argv `windows_style_split` models.
#[cfg(windows)]
fn real_split(cmdline: &str) -> Vec<String> {
    let (executable, arguments) = crate::backend::scm::manager::split_command_line(cmdline);
    // The splitter reports a failed split as no executable.
    assert!(
        !executable.as_os_str().is_empty(),
        "CommandLineToArgvW failed for {cmdline:?}"
    );
    std::iter::once(executable.to_string_lossy().into_owned())
        .chain(arguments)
        .collect()
}

#[cfg(windows)]
#[skuld::test]
fn windows_style_split_matches_real_command_line_to_argv_w() {
    let cmdlines = [
        windows_style_command_line("frpc", &["-c", "frpc.toml"]),
        windows_style_command_line(
            r"C:\Program Files\frp\frpc.exe",
            &["-c", r"C:\Program Files\frp\frpc.toml"],
        ),
        windows_style_command_line("frpc", &[r#"--features="default""#]),
        windows_style_command_line("frpc", &[r#"--name="quoted value""#]),
        windows_style_command_line("frpc", &[r"C:\output dir\"]),
        windows_style_command_line("frpc", &[r"trailing\\"]),
        windows_style_command_line(r"C:\no\spaces\here\", &["arg"]),
        windows_style_command_line("frpc", &[""]),
        // The residual limitation itself: pinning that the real API and
        // this splitter still *agree* on the corrupted result confirms
        // `windows_style_split` models reality here, even though reality
        // does not round-trip.
        windows_style_command_line(r"C:\some\directory with\spaces\", &["argument2"]),
    ];

    for cmdline in cmdlines {
        assert_eq!(
            windows_style_split(&cmdline),
            real_split(&cmdline),
            "windows_style_split disagrees with the real CommandLineToArgvW for {cmdline:?}"
        );
    }
}

// FailureActions ======================================================================================================

#[skuld::test]
fn simple_kind_maps_restart_to_failure_actions_like_managed() {
    let mut spec = service_fields(simple_spec());
    spec.restart = Restart::OnFailure;
    spec.restart_delay = Some(Duration::from_secs(42));
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let fa = build(&spec)
        .failure_actions
        .expect("restart: on-failure must configure recovery actions: SCM does every restart for a simple daemon");
    assert_eq!(fa.delay, Duration::from_secs(42));
    assert_eq!(fa.reset_period, FAILURE_RESET_PERIOD);
    assert!(
        fa.on_non_crash_failures,
        "without the flag, a clean non-zero report never restarts"
    );

    let spec = ServiceSpec::new(ServiceFields {
        restart: Restart::Never,
        ..service_fields(spec)
    })
    .map(DaemonSpec::from)
    .unwrap();
    assert_eq!(build(&spec).failure_actions, None);
}

#[skuld::test]
fn simple_kind_default_restart_delay_when_unset() {
    let mut spec = service_fields(simple_spec());
    spec.restart = Restart::OnFailure;
    spec.restart_delay = None;
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();

    let fa = build(&spec).failure_actions.expect("recovery actions");
    assert_eq!(fa.delay, DEFAULT_RESTART_DELAY);
}

#[skuld::test]
fn the_two_kinds_get_the_same_failure_actions_for_every_restart_value() {
    for restart in [Restart::Never, Restart::OnFailure] {
        for restart_delay in [None, Some(Duration::from_secs(42))] {
            let mut simple = service_fields(simple_spec());
            simple.restart = restart;
            simple.restart_delay = restart_delay;
            let simple = ServiceSpec::new(simple).map(DaemonSpec::from).unwrap();
            let mut managed = service_fields(managed_spec());
            managed.restart = restart;
            managed.restart_delay = restart_delay;
            let managed = ServiceSpec::new(managed).map(DaemonSpec::from).unwrap();

            assert_eq!(
                build(&simple).failure_actions,
                build(&managed).failure_actions,
                "restart {restart:?}, delay {restart_delay:?}"
            );
        }
    }
}

#[skuld::test]
fn managed_kind_sets_on_non_crash_failures() {
    let reg = build(&managed_spec());
    let fa = reg
        .failure_actions
        .expect("restart: on-failure must configure recovery actions");
    assert!(
        fa.on_non_crash_failures,
        "without SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, a clean non-zero exit never restarts"
    );
}

#[skuld::test]
fn managed_kind_maps_restart_delay_to_action_delay() {
    let mut spec = service_fields(managed_spec());
    spec.restart_delay = Some(Duration::from_secs(42));
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let reg = build(&spec);

    let fa = reg
        .failure_actions
        .expect("restart: on-failure must configure recovery actions");
    assert_eq!(fa.delay, Duration::from_secs(42));
}

#[skuld::test]
fn managed_kind_default_restart_delay_when_unset() {
    let mut spec = service_fields(managed_spec());
    spec.restart_delay = None;
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let reg = build(&spec);

    let fa = reg
        .failure_actions
        .expect("restart: on-failure must configure recovery actions");
    assert_eq!(fa.delay, DEFAULT_RESTART_DELAY);
}

#[skuld::test]
fn managed_kind_with_restart_never_has_no_failure_actions() {
    let mut spec = service_fields(managed_spec());
    spec.restart = Restart::Never;
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let reg = build(&spec);

    assert_eq!(
        reg.failure_actions, None,
        "restart: never must not silently become auto-restart-on-failure on this one platform"
    );
}

#[skuld::test]
fn registration_refuses_restart_always() {
    for spec in [managed_spec(), simple_spec()] {
        let spec = ServiceSpec::new(ServiceFields {
            restart: Restart::Always,
            ..service_fields(spec)
        })
        .map(DaemonSpec::from)
        .unwrap();
        let err = registration(&spec, &identity(), &|| Ok(host())).expect_err("`restart: always` must be refused");

        assert!(
            matches!(&err, Error::Invalid { daemon, .. } if daemon.as_str() == "frpc"),
            "{err:?}"
        );
        assert_eq!(
            err.report().to_string(),
            "`frpc`: `restart: always` cannot be honoured by the scm backend: SCM recovery actions never fire after a \
             clean exit. To keep `always` on systemd and launchd, set `backend-specific: scm: { restart: on-failure }`"
        );
        assert_eq!(err.hints().len(), 1, "{err:?}");
    }
}

// The executable must survive the `windows-service` writer ============================================================

// These executables are Windows paths, which `ServiceSpec::new` accepts only on a Windows host.

#[cfg(windows)]
fn managed_with_executable(executable: &str) -> DaemonSpec {
    ServiceSpec::new(base_fields("frpc", vec![executable.to_string(), "arg".to_string()]))
        .map(DaemonSpec::from)
        .unwrap()
}

/// Executables whose `argv[0]` the writer reads back exactly, and ones it does not.
#[cfg(windows)]
const EXECUTABLES_THE_WRITER_KEEPS: &[&str] = &[
    r"C:\frpc",
    r"C:\no\spaces\here",
    r"C:\no\spaces\here\",
    r"C:\no\spaces\here\\",
    r"C:\some dir\x",
    r"C:\some\back\slashes dir\x\y",
];
#[cfg(windows)]
const EXECUTABLES_THE_WRITER_MANGLES: &[&str] = &[
    r"C:\some dir\x\",
    r"C:\some dir\x\\",
    r"C:\some dir\x\\\",
    r#"C:\some"dir\x"#,
    r#"C:\a"b"#,
];

#[cfg(windows)]
#[skuld::test]
fn managed_refuses_an_executable_the_writer_would_mangle() {
    for executable in EXECUTABLES_THE_WRITER_MANGLES {
        let spec = managed_with_executable(executable);
        let err = registration(&spec, &identity(), &no_host).expect_err(&format!(
            "{executable:?} is rewritten by the writer and must be refused"
        ));

        assert!(
            matches!(&err, Error::Invalid { daemon, .. } if daemon.as_str() == "frpc"),
            "{err:?}"
        );
        let text = err.to_string();
        assert!(text.contains("service registration"), "the reason is missing: {text}");
        assert!(!text.contains("systemd"), "wrong backend named: {text}");
        // The user wrote `command[0]`; the message names it and the path it became.
        assert!(text.contains("`command[0]`"), "{executable:?}: {text}");
        assert!(text.contains(&format!("{executable:?}")), "{executable:?}: {text}");
        assert!(
            !text.contains("shim"),
            "{executable:?}: a spec error is not the shim's: {text}"
        );
    }
}

/// The message names the triggering character, not always "a space" (a shim path can hold a tab).
#[cfg(windows)]
#[skuld::test]
fn the_refusal_names_the_character_that_forced_the_quoting() {
    let cases = [
        (r#"C:\a"b"#, "double quote", "space"),
        (r#"C:\a b"c"#, "double quote", "space"),
        (r"C:\a b\", "space", "double quote"),
    ];
    for (executable, named, not_named) in cases {
        let err = registration(&managed_with_executable(executable), &identity(), &no_host)
            .expect_err(&format!("{executable:?} must be refused"));
        let text = err.to_string();
        assert!(text.contains(named), "{executable:?} should name a {named}: {text}");
        assert!(
            !text.contains(not_named),
            "{executable:?} must not name a {not_named}: {text}"
        );
    }

    let shim_cases = [
        (r#"C:\a"b\x"#, "double quote", "tab"),
        ("C:\\a\tb\\", "tab", "space"),
        ("C:\\a\nb\\", "newline", "space"),
        ("C:\\a\u{b}b\\", "vertical tab", "space"),
    ];
    for (shim, named, not_named) in shim_cases {
        let err = install_registration(&simple_spec(), &identity(), &|| Ok(host_at(shim)))
            .expect_err(&format!("{shim:?} must be refused"));
        let text = err.to_string();
        assert!(text.contains(named), "{shim:?} should name a {named}: {text}");
        assert!(
            !text.contains(not_named),
            "{shim:?} must not name a {not_named}: {text}"
        );
    }
}

#[cfg(windows)]
#[skuld::test]
fn managed_accepts_an_executable_the_writer_keeps() {
    for executable in EXECUTABLES_THE_WRITER_KEEPS {
        let spec = managed_with_executable(executable);
        registration(&spec, &identity(), &no_host).unwrap_or_else(|e| panic!("{executable:?}: {e}"));
    }
}

/// The refusal is exactly the set the writer does not round-trip, for the `argv[0]` rule the real
/// `CommandLineToArgvW` applies (`windows_style_split_matches_real_command_line_to_argv_w`).
#[cfg(windows)]
#[skuld::test]
fn executable_refusal_matches_what_the_writer_loses() {
    for executable in EXECUTABLES_THE_WRITER_KEEPS
        .iter()
        .chain(EXECUTABLES_THE_WRITER_MANGLES)
    {
        let read_back = windows_style_split(&windows_style_command_line(executable, &["arg"]));
        let refused = registration(&managed_with_executable(executable), &identity(), &no_host).is_err();
        assert_eq!(
            refused,
            read_back[0] != *executable,
            "{executable:?} reads back as {:?}",
            read_back[0]
        );
    }
}

/// The shim path goes through the same writer, so the install and `diff` refuse a bad one
/// (`install_registration`).
#[skuld::test]
fn simple_refuses_a_shim_path_the_writer_would_mangle() {
    let shim = PathBuf::from(r"C:\Program Files\Goetia\");
    let err = install_registration(&simple_spec(), &identity(), &|| Ok(host_at(&shim)))
        .expect_err("a mangled shim path must be refused");
    let text = err.to_string();
    assert!(text.contains("service registration"), "{text}");
    // No manifest sets the host path, and any provider's host reaches here: the message names it
    // as the service host, with its forcing character, and does not blame `command[0]`.
    assert!(
        text.contains(&format!(
            "the service host path {:?} cannot be written into the service registration: it holds a space, so \
             the Windows service registration writer wraps it in quotes and doubles the backslashes it ends in, \
             which SCM reads literally, so SCM would start a different path",
            shim.display().to_string()
        )),
        "{text}"
    );
    assert!(!text.contains("goetia-shim"), "{text}");
    assert!(!text.contains("command[0]"), "{text}");

    install_registration(&simple_spec(), &identity(), &|| Ok(host())).unwrap();
}

/// Rendering a `protocol: plain` daemon never fails for the shim path, whatever it is.
#[skuld::test]
fn rendering_a_simple_daemon_does_not_judge_the_shim_path() {
    for shim in [r"C:\Program Files\Goetia\", r#"C:\a"b\x"#] {
        registration(&simple_spec(), &identity(), &|| Ok(host_at(shim))).unwrap_or_else(|e| panic!("{shim:?}: {e}"));
    }
}

/// What install writes and `diff` shows is the registration, once the shim path is accepted.
#[skuld::test]
fn an_accepted_shim_path_gives_the_registration_itself() {
    let host = host();
    let installed = install_registration(&simple_spec(), &identity(), &|| Ok(host.clone())).unwrap();
    let rendered = registration(&simple_spec(), &identity(), &|| Ok(host.clone())).unwrap();
    assert_eq!(installed.to_string(), rendered.to_string());
}

/// A `protocol: native` daemon has no shim: its own `command[0]` is what is judged, at rendering.
#[skuld::test]
fn a_managed_daemon_is_not_held_to_the_shim_path() {
    install_registration(&managed_spec(), &identity(), &|| {
        Ok(host_at(r"C:\Program Files\Goetia\"))
    })
    .unwrap();
}

#[skuld::test]
fn registration_accepts_never_and_on_failure() {
    for restart in [Restart::Never, Restart::OnFailure] {
        for spec in [managed_spec(), simple_spec()] {
            let spec = ServiceSpec::new(ServiceFields {
                restart,
                ..service_fields(spec)
            })
            .map(DaemonSpec::from)
            .unwrap();
            registration(&spec, &identity(), &|| Ok(host())).unwrap_or_else(|e| panic!("{restart:?}: {e}"));
        }
    }
}

#[skuld::test]
fn managed_kind_clamps_absurdly_long_restart_delay() {
    // One millisecond past what a DWORD of milliseconds (SC_ACTION.Delay)
    // can express.
    let spec = ServiceSpec::new(ServiceFields {
        restart_delay: Some(MAX_SC_ACTION_DELAY + Duration::from_millis(1)),
        ..service_fields(managed_spec())
    })
    .map(DaemonSpec::from)
    .unwrap();
    let reg = registration(&spec, &identity(), &|| Ok(host())).unwrap();

    let fa = reg
        .failure_actions
        .expect("restart: on-failure must configure recovery actions");
    assert_eq!(
        fa.delay, MAX_SC_ACTION_DELAY,
        "an out-of-range delay must be clamped, not passed through to a value that panics \
         inside windows-service's ServiceAction::to_raw"
    );
    // Warning coverage for an over-long delay lives in `spec::backend`'s
    // tests, gated by `BackendKind::Scm.warn` rather than by this generator.
}

#[skuld::test]
fn a_sub_millisecond_restart_delay_rounds_up_to_the_whole_millisecond_scm_stores() {
    for (delay, stored_ms) in [
        (Duration::from_micros(1500), 2u64),
        (Duration::from_micros(500), 1),
        (Duration::from_nanos(1500), 1),
        (Duration::from_nanos(1), 1),
        (Duration::from_millis(7), 7),
        (Duration::ZERO, 0),
    ] {
        let mut spec = service_fields(managed_spec());
        spec.restart_delay = Some(delay);
        let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
        let reg = build(&spec);
        let fa = reg.failure_actions.expect("on-failure configures recovery actions");
        assert_eq!(fa.delay, Duration::from_millis(stored_ms), "delay {delay:?}");

        // What `read_failure_actions` returns for the whole-ms value `apply_failure_actions` wrote.
        let mut read_back = reg.clone();
        read_back.failure_actions = Some(FailureActions {
            delay: Duration::from_millis(u64::try_from(fa.delay.as_millis()).unwrap()),
            ..fa
        });
        assert_eq!(
            reg.to_string(),
            read_back.to_string(),
            "desired and read-back text must agree for {delay:?}, or every later install is a Conflict"
        );
    }
}

#[skuld::test]
fn rounding_a_restart_delay_up_never_passes_the_scm_maximum() {
    for delay in [
        MAX_SC_ACTION_DELAY - Duration::from_millis(1) + Duration::from_nanos(1),
        MAX_SC_ACTION_DELAY + Duration::from_nanos(1),
        Duration::MAX,
    ] {
        let mut spec = service_fields(managed_spec());
        spec.restart_delay = Some(delay);
        let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
        let fa = build(&spec).failure_actions.expect("recovery actions");
        assert_eq!(fa.delay, MAX_SC_ACTION_DELAY, "delay {delay:?}");
    }
}

#[skuld::test]
fn managed_kind_restart_delay_within_bound_does_not_clamp() {
    let mut spec = service_fields(managed_spec());
    spec.restart_delay = Some(Duration::from_secs(42));
    let spec = ServiceSpec::new(spec).map(DaemonSpec::from).unwrap();
    let reg = registration(&spec, &identity(), &|| Ok(host())).unwrap();

    let fa = reg
        .failure_actions
        .expect("restart: on-failure must configure recovery actions");
    assert_eq!(
        fa.delay,
        Duration::from_secs(42),
        "a restart-delay well within SC_ACTION.Delay's range must pass through unclamped"
    );
}

// extract =============================================================================================================

#[skuld::test]
fn parameters_round_trip_through_extract() {
    let spec = managed_spec();
    let reg = build(&spec);

    let blob = extract(&reg.parameters, &[])
        .expect("a freshly generated registration's parameters must decode")
        .expect("a freshly generated registration's parameters must carry the marker");
    assert_eq!(blob.spec, spec);
    assert_eq!(blob.schema, blob::SCHEMA);
    assert_eq!(blob.version, crate::version());
}

#[skuld::test]
fn display_is_the_generation_invariant() {
    let spec = managed_spec();
    let id = identity();
    let host = host();

    let original = registration(&spec, &id, &|| Ok(host.clone())).unwrap();
    let recovered_spec = extract(&original.parameters, &[]).unwrap().unwrap().spec;
    let regenerated = registration(&recovered_spec, &id, &|| Ok(host.clone())).unwrap();

    assert_eq!(
        original.to_string(),
        regenerated.to_string(),
        "regenerating from the extracted spec must render identically to the original"
    );
}

#[skuld::test]
fn extract_returns_none_for_foreign_parameters() {
    let parameters = BTreeMap::from([("AppDirectory".to_string(), r"C:\nssm\app".to_string())]);
    assert_eq!(extract(&parameters, &[]).unwrap(), None);
}

#[skuld::test]
fn extract_errors_on_corrupt_blob_in_parameters() {
    let reg = build(&managed_spec());
    let mut parameters = reg.parameters;
    parameters.insert(FIELD_SPEC.to_string(), "not valid base64 !!!".to_string());

    extract(&parameters, &[]).expect_err("a corrupt Spec value must not decode");
}

/// `Schema` and `Version` are copies for a person reading the registry; `Spec` is the only value
/// read for meaning, so any state of the copies leaves the decoded blob unchanged.
#[skuld::test]
fn extract_does_not_read_schema_or_version() {
    let reg = build(&managed_spec());
    let mut parameters = reg.parameters;
    parameters.insert(FIELD_SCHEMA.to_string(), "not-a-number".to_string());
    parameters.insert(FIELD_VERSION.to_string(), "0.0.0-not-the-real-version".to_string());
    let with_wrong_copies = extract(&parameters, &[]).expect("wrong copies").expect("still ours");

    parameters.remove(FIELD_SCHEMA);
    parameters.remove(FIELD_VERSION);
    let without_copies = extract(&parameters, &[]).expect("no copies").expect("still ours");

    assert_eq!(with_wrong_copies.spec, managed_spec());
    assert_eq!(without_copies.spec, managed_spec());
}

#[skuld::test]
fn extract_errors_on_missing_spec_field() {
    let reg = build(&managed_spec());
    let mut parameters = reg.parameters;
    parameters.remove(FIELD_SPEC);

    let err = extract(&parameters, &[]).expect_err("Marker present without Spec must not silently decode");
    assert!(err.to_string().contains(FIELD_SPEC));
}

#[skuld::test]
fn extract_names_the_type_of_a_spec_that_is_stored_but_not_a_string() {
    let reg = build(&managed_spec());
    let mut parameters = reg.parameters;
    parameters.remove(FIELD_SPEC);
    let strays = [Stray::Value {
        name: "spec".encode_utf16().collect(),
        vtype: 4,
    }];

    let err = extract(&parameters, &strays).expect_err("a Spec that is not a string must not decode");

    let text = err.to_string();
    assert!(text.contains("REG_DWORD"), "{text}");
    assert!(!text.contains("missing"), "{text}");
}

#[skuld::test]
fn extract_says_a_spec_of_a_string_type_is_not_valid_text() {
    for vtype in [1, 2, 7] {
        let reg = build(&managed_spec());
        let mut parameters = reg.parameters;
        parameters.remove(FIELD_SPEC);
        let strays = [Stray::Value {
            name: "Spec".encode_utf16().collect(),
            vtype,
        }];

        let err = extract(&parameters, &strays).expect_err("a Spec that is not text must not decode");

        let text = err.to_string();
        assert!(
            text.contains(&format!("{} that is not valid text", type_name(vtype))),
            "{text}"
        );
        assert!(!text.contains("not as a string"), "{text}");
    }
}

#[skuld::test]
fn field_named_folds_ascii_case_to_goetias_spelling_and_knows_no_other_name() {
    assert_eq!(field_named("sPeC"), Some(FIELD_SPEC));
    assert_eq!(field_named("Marker"), Some(FIELD_MARKER));
    assert_eq!(field_named("Markers"), None);
    assert_eq!(field_named(""), None);
}

// Display =============================================================================================================

/// A registration built from a spec has no strays, so the text of a readback that has none is the
/// text of what goetia wants; one that has any differs, and says which.
#[skuld::test]
fn a_stray_parameter_is_drift_the_text_names() {
    let wanted = build(&managed_spec());
    assert!(wanted.stray_parameters.is_empty());
    assert!(!wanted.to_string().contains("Stray"), "{wanted}");

    for stray in [
        Stray::Value {
            name: "Marker".encode_utf16().collect(),
            vtype: 2,
        },
        Stray::Value {
            name: vec![0xD800],
            vtype: 0x20,
        },
        Stray::Subkey {
            name: "Sub
key"
            .encode_utf16()
            .collect(),
        },
    ] {
        let on_disk = ScmRegistration {
            stray_parameters: vec![stray.clone()],
            ..wanted.clone()
        };

        assert_ne!(on_disk.to_string(), wanted.to_string(), "{stray:?}");
        assert!(on_disk.to_string().contains(&stray.to_string()), "{stray:?}: {on_disk}");
    }
}

#[skuld::test]
fn display_excludes_boot_enablement() {
    let reg = build(&managed_spec());
    let text = reg.to_string();
    let lower = text.to_lowercase();

    for forbidden in ["boot", "auto_start", "demand_start", "startup", "enable"] {
        assert!(
            !lower.contains(forbidden),
            "the text must not mention boot enablement (found `{forbidden}` in:\n{text}\n) — it is a property \
             of the installation, not the service, and excluded from every drift comparison"
        );
    }
}

#[skuld::test]
fn display_escapes_display_name_and_parameter_values_for_injectivity() {
    let mut reg = build(&managed_spec());
    reg.display_name = "line one\nline two".to_string();
    reg.parameters.insert("Extra".to_string(), "a\nb".to_string());

    let text = reg.to_string();

    // Readback data (`ServiceConfig::display_name`, an arbitrary
    // `Parameters` value) is not covered by the injection gate that keeps
    // goetia-authored strings newline-free, so `Display` must escape it
    // itself rather than let it forge extra lines indistinguishable from
    // real fields.
    assert!(
        text.contains("DisplayName: \"line one\\nline two\""),
        "display_name's newline must be escaped, not literal:\n{text}"
    );
    assert!(
        text.contains("  Extra: \"a\\nb\""),
        "a Parameters value's newline must be escaped, not literal:\n{text}"
    );
    assert!(
        !text.contains("line one\nline two"),
        "the literal newline must never appear unescaped in the rendered text:\n{text}"
    );
}

#[skuld::test]
fn display_output_format_is_pinned() {
    let reg = ScmRegistration {
        name: "frpc".to_string(),
        display_name: "FRP tunnel client".to_string(),
        executable: PathBuf::from(r"C:\opt\frp\frpc.exe"),
        arguments: vec!["-c".to_string(), "frpc.toml".to_string()],
        account: None,
        failure_actions: Some(FailureActions {
            delay: Duration::from_secs(1),
            reset_period: Duration::from_secs(86_400),
            on_non_crash_failures: true,
        }),
        preshutdown: Some(Duration::from_secs(40)),
        environment: vec!["A=1".to_string(), "B=x y".to_string()],
        parameters: BTreeMap::from([
            ("Marker".to_string(), "goetia".to_string()),
            ("Schema".to_string(), "1".to_string()),
        ]),
        stray_parameters: Vec::new(),
    };

    // Every line `Display` itself controls (labels, order, indentation,
    // `{:?}` quoting) is pinned literally; the two duration substrings
    // are computed through the same `humantime::format_duration` call
    // `Display` uses, since that formatting is humantime's contract, not
    // `Display`'s.
    let delay_text = humantime::format_duration(Duration::from_secs(1));
    let reset_period_text = humantime::format_duration(Duration::from_secs(86_400));
    let expected = [
        "Name: frpc".to_string(),
        "DisplayName: \"FRP tunnel client\"".to_string(),
        "Account: \"LocalSystem\"".to_string(),
        format!("Executable: {:?}", PathBuf::from(r"C:\opt\frp\frpc.exe")),
        "Arguments:".to_string(),
        "  - \"-c\"".to_string(),
        "  - \"frpc.toml\"".to_string(),
        "FailureActions:".to_string(),
        format!("  Delay: {delay_text}"),
        format!("  ResetPeriod: {reset_period_text}"),
        "  OnNonCrashFailures: true".to_string(),
        "PreshutdownTimeout: 40s".to_string(),
        "Environment:".to_string(),
        "  \"A=1\"".to_string(),
        "  \"B=x y\"".to_string(),
        "Parameters:".to_string(),
        "  Marker: \"goetia\"".to_string(),
        "  Schema: \"1\"".to_string(),
    ]
    .into_iter()
    .map(|line| format!("{line}\n"))
    .collect::<String>();

    assert_eq!(reg.to_string(), expected);
}

/// `decide` compares the `Display` text, so it is the canonical text itself, not a second rendering.
#[skuld::test]
fn a_registration_displays_as_its_canonical_text() {
    let reg = ScmRegistration {
        name: "x".to_string(),
        display_name: "X".to_string(),
        executable: PathBuf::from("a"),
        arguments: vec![],
        account: None,
        failure_actions: None,
        preshutdown: None,
        environment: vec![],
        parameters: BTreeMap::from([("k".to_string(), "v".to_string())]),
        stray_parameters: Vec::new(),
    };

    assert_eq!(
        format!("{reg}"),
        "Name: x\nDisplayName: \"X\"\nAccount: \"LocalSystem\"\nExecutable: \"a\"\nArguments:\n\
         FailureActions: none\nEnvironment:\nParameters:\n  k: \"v\"\n"
    );
}

// Stop action =========================================================================================================

fn with_stop_action(spec: DaemonSpec, stop_action: StopAction) -> DaemonSpec {
    ServiceSpec::new(ServiceFields {
        stop_action,
        ..service_fields(spec)
    })
    .map(DaemonSpec::from)
    .unwrap()
}

fn written(signal: &str, timeout: Option<u64>) -> StopAction {
    StopAction {
        send_signal: signal.parse::<StopSignal>().unwrap(),
        timeout: timeout.map(Duration::from_secs),
    }
}

/// The stop action is carried in the blob, and reaches SCM only as the pre-shutdown time of a plain service: the
/// timeout changes that, and nothing else of the registration; a native service's has none.
#[skuld::test]
fn a_stop_action_is_carried_in_the_blob_and_changes_only_the_preshutdown_time_of_a_plain_service() {
    for (spec, before, after) in [
        (managed_spec(), None, None),
        (simple_spec(), millis(40_000), millis(100_000)),
    ] {
        let plain = build(&spec);
        let spec = with_stop_action(spec, written("terminate", Some(90)));
        let with = build(&spec);

        assert_eq!(plain.preshutdown, before);
        assert_eq!(with.preshutdown, after);
        let blob = crate::blob::decode(&with.parameters[FIELD_SPEC]).unwrap();
        assert_eq!(blob.spec, spec);
        // The rest of the registration, as a whole: only the time and the blob that carries the action differ.
        let mut parameters = with.parameters.clone();
        parameters.insert(FIELD_SPEC.to_string(), plain.parameters[FIELD_SPEC].clone());
        assert_eq!(
            ScmRegistration {
                preshutdown: plain.preshutdown,
                parameters,
                ..with
            },
            plain
        );
    }
}

// Pre-shutdown time ---------------------------------------------------------------------------------------------------

fn millis(n: u64) -> Option<Duration> {
    Some(Duration::from_millis(n))
}

/// A plain service is given as long to stop at a system shutdown as a `stop` gives it
/// ([`StopAction::longest_stop`]): the `timeout` and the teardown margin, the largest value the field holds for no
/// timeout, and the margin alone for `kill`.
#[skuld::test]
fn a_plain_services_preshutdown_time_is_its_stop_actions_longest_wait() {
    for (action, expected) in [
        (StopAction::default(), millis(40_000)),
        (written("interrupt", Some(5)), millis(15_000)),
        (written("terminate", None), millis(0xFFFF_FFFF)),
        (written("kill", None), millis(10_000)),
        (written("wm-close", Some(30)), millis(40_000)),
        (written("terminate", Some(86_400)), millis(86_410_000)),
    ] {
        let spec = with_stop_action(simple_spec(), action);
        assert_eq!(build(&spec).preshutdown, expected, "{action:?}");
        assert_eq!(
            install_registration(&spec, &identity(), &|| Ok(host()))
                .unwrap()
                .preshutdown,
            expected,
            "{action:?}"
        );
    }
}

/// goetia does not run a native service's stop, so it sets nothing of its own: the value is the service's.
#[skuld::test]
fn a_native_service_gets_no_preshutdown_time() {
    for action in [
        StopAction::default(),
        written("terminate", Some(120)),
        written("terminate", None),
    ] {
        let spec = with_stop_action(managed_spec(), action);
        assert_eq!(build(&spec).preshutdown, None, "{action:?}");
        assert!(!build(&spec).to_string().contains("Preshutdown"), "{action:?}");
    }
}

/// The text a diff compares has the value, so one that differs from what is wanted is an update: a service installed
/// before this reads 10 000 ms (Windows' default), and a changed `timeout` changes the wanted value.
#[skuld::test]
fn a_preshutdown_time_that_differs_from_the_wanted_one_is_drift() {
    let wanted = build(&simple_spec());
    assert_eq!(wanted.preshutdown, millis(40_000));
    assert!(wanted.to_string().contains("PreshutdownTimeout: 40s\n"), "{wanted}");

    let installed_before = ScmRegistration {
        preshutdown: Some(DEFAULT_PRESHUTDOWN),
        ..wanted.clone()
    };
    assert_ne!(installed_before.to_string(), wanted.to_string());

    let patient = build(&with_stop_action(simple_spec(), written("terminate", Some(120))));
    assert_ne!(patient.to_string(), wanted.to_string(), "a changed timeout");

    // `kill` wants the teardown margin alone, which is the default a service that never set one reads.
    let kill = build(&with_stop_action(simple_spec(), written("kill", None)));
    let unset = ScmRegistration {
        preshutdown: Some(DEFAULT_PRESHUTDOWN),
        ..kill.clone()
    };
    assert_eq!(unset.to_string(), kill.to_string());
}

/// A pre-shutdown time of the largest value the field holds is what `timeout: null` asks for, and the text a preview
/// or a diff prints says so, not a duration of months; a value one millisecond short of it is a duration.
#[skuld::test]
fn a_pre_shutdown_time_of_the_largest_value_is_shown_as_none() {
    let no_timeout = build(&with_stop_action(simple_spec(), written("terminate", None)));
    assert_eq!(no_timeout.preshutdown, millis(u64::from(u32::MAX)));
    assert!(
        no_timeout.to_string().contains(
            "PreshutdownTimeout: none (the largest value the field holds)
"
        ),
        "{no_timeout}"
    );

    let almost = ScmRegistration {
        preshutdown: millis(u64::from(u32::MAX) - 1),
        ..no_timeout
    };
    assert!(!almost.to_string().contains("none"), "{almost}");
}

/// What an install writes: the wanted value; for a service that goetia registered as plain and now registers as native,
/// Windows' default once (goetia wrote the old value and leaves none of its own behind); else nothing.
#[skuld::test]
fn a_change_from_plain_to_native_puts_the_default_back_once() {
    let wanted = millis(40_000);
    assert_eq!(preshutdown_to_write(wanted, true), wanted);
    assert_eq!(preshutdown_to_write(wanted, false), wanted);
    assert_eq!(preshutdown_to_write(None, true), Some(DEFAULT_PRESHUTDOWN));
    assert_eq!(
        preshutdown_to_write(None, false),
        None,
        "a native service that was native, or that goetia did not register as plain, keeps its own value"
    );
}

/// Which services have a pre-shutdown time of goetia's: a plain service, never a native one.
#[skuld::test]
fn only_a_plain_service_has_a_preshutdown_time_of_goetias() {
    assert!(sets_preshutdown(&simple_spec()));
    assert!(!sets_preshutdown(&managed_spec()));
    assert!(!sets_preshutdown(&crate::testing::task(
        "frpc",
        vec![program("frpc-agent")],
        None
    )));
}

#[skuld::test]
fn a_hosted_service_takes_every_signal_windows_can_send() {
    for signal in [
        "terminate",
        "interrupt",
        "quit",
        "kill",
        "ctrl-c",
        "ctrl-break",
        "wm-close",
    ] {
        let send_signal = signal.parse::<StopSignal>().unwrap();
        let spec = with_stop_action(
            simple_spec(),
            StopAction {
                send_signal,
                timeout: StopAction::default_timeout(send_signal),
            },
        );
        registration(&spec, &identity(), &|| Ok(host())).unwrap_or_else(|e| panic!("{signal}: {e}"));
    }
}

#[skuld::test]
fn a_native_signal_is_refused_naming_windows() {
    let spec = with_stop_action(simple_spec(), written("sigusr1", Some(30)));
    let err = registration(&spec, &identity(), &|| Ok(host())).expect_err("a systemd signal");
    assert!(
        matches!(&err, Error::Invalid { daemon, message, .. }
            if daemon.as_str() == "frpc" && message.contains("`send-signal: SIGUSR1` is refused on scm")),
        "{err:?}"
    );
}

#[skuld::test]
fn a_native_service_handles_its_own_stop_so_a_signal_is_refused_and_a_timeout_is_not() {
    let patient = with_stop_action(managed_spec(), written("terminate", Some(120)));
    registration(&patient, &identity(), &no_host).expect("a timeout is the CLI's wait");

    let quit = with_stop_action(managed_spec(), written("quit", Some(30)));
    let err = registration(&quit, &identity(), &no_host).expect_err("a signal for a service that speaks SCM");
    let text = err.to_string();
    assert!(
        text.contains("`stop-action.send-signal`") && text.contains("SCM's own stop"),
        "{text}"
    );
}
