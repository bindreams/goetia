//! CLI behavior tests that need no `ServiceManager` at all, run against the
//! real compiled `goetia` binary (`CARGO_BIN_EXE_goetia`, never a runtime
//! `cargo` invocation, per the Global Constraints).
//!
//! Everything here is either pure (`install --dry-run`, `show -f`) or
//! deliberately exercises `main.rs`'s real wiring to
//! `goetia::manager::native()`, which errors on any platform but Linux,
//! macOS and Windows. Behavior that needs a
//! *working* manager lives in `tests/cli_dispatch.rs` instead, dispatched
//! in-process against the fake.

use std::path::Path;
use std::process::{Command, Output};

#[path = "support/mod.rs"]
mod support;

#[cfg(windows)]
use support::{Group, scm_group};

fn main() {
    goetia::testing::run_all();
}

fn goetia_bin() -> &'static str {
    env!("CARGO_BIN_EXE_goetia")
}

fn spawn_cli(args: &[&str], cwd: &Path) -> Output {
    Command::new(goetia_bin())
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap_or_else(|e| panic!("spawn goetia {args:?}: {e}"))
}

fn run_cli(args: &[&str], cwd: &Path) -> (i32, String, String) {
    let output = spawn_cli(args, cwd);
    let code = output
        .status
        .code()
        .unwrap_or_else(|| panic!("goetia {args:?} was killed by a signal: {:?}", output.status));
    (
        code,
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn write_manifest(dir: &Path, yaml: &str) {
    std::fs::write(dir.join("goetia.yaml"), yaml).expect("write goetia.yaml fixture");
}

// native() wiring =====================================================================================================

/// `goetia daemon list` needs no elevation but does need a manager, so it is
/// the cleanest proof that the real binary is wired to
/// `goetia::manager::native()` and not to the fake: on a platform with no
/// backend, that means failing with `native()`'s exact message rather than
/// panicking.
#[skuld::test]
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn unimplemented_backend_names_the_platform_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();

    let (code, out, err) = run_cli(&["daemon", "list"], dir.path());

    assert_eq!(
        code, 1,
        "stdout:
{out}
stderr:
{err}"
    );
    let expected = format!("no backend for {} yet", std::env::consts::OS);
    assert!(err.contains(&expected), "stderr should name the missing backend: {err}");
}

/// On every supported platform, `goetia daemon list` reaches a real manager
/// and needs no elevation. The proof of correct wiring is an empty `errors`:
/// a genuinely unwired manager reports `native()`'s "no backend" there, as
/// `unavailable` at exit `1` — the fake would also answer cleanly here, so
/// this rules out exactly the one wrong wiring this module exists to catch.
/// Holds `UNIT_DIR_EXCLUSIVE` on Linux and macOS: this runs a real `daemon list` over the host's own
/// artifact directories, so it takes turns with the tests that make them hostile. Holds `SCM_DENIAL`
/// on Windows: a concurrent service-object denial makes `list` report an `errors` entry, which the
/// check below refuses. Both are held everywhere; each is inert on the platform with no other
/// holder.
///
/// `support::list_json` ties the exit code to the `--json` document: `errors`
/// empty, and `4` exactly when `undetermined` is not.
#[skuld::test(labels = [UNIT_DIR_EXCLUSIVE, SCM_DENIAL], serial = UNIT_DIR_EXCLUSIVE | SCM_DENIAL)]
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn native_backend_answers_list_unelevated() {
    let dir = tempfile::tempdir().unwrap();

    support::list_json(|args| spawn_cli(args, dir.path()));
}

/// Shared with the systemd and launchd integration binaries, by label *name*: any test that reads
/// or writes the host's real unit or plist directories takes this. A FIFO test makes them hostile
/// to a concurrent unguarded reader, and a FIFO regression would then hang the suite instead of
/// failing the one guarded test. Windows has no such hazard; its SCM denials have `SCM_DENIAL`.
#[skuld::label]
const UNIT_DIR_EXCLUSIVE: skuld::Label;

/// Shared with the SCM and shim integration binaries, by label *name*; see its declaration in
/// `tests/scm_integration/managed.rs`.
#[skuld::label]
const SCM_DENIAL: skuld::Label;

// Pure paths: no elevation, no manager ================================================================================

#[skuld::test]
fn dry_run_needs_no_elevation() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(dir.path(), "id: frpc\ncommand: [frpc]\n");

    let (code, out, err) = run_cli(&["daemon", "install", "--dry-run"], dir.path());

    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("frpc"), "{out}");
}

/// A `cargo build`/`cargo install` goetia.exe has no stock shim embedded, so its preview of a
/// `protocol: plain` daemon names the copy of the `goetia-shim.exe` beside it, under its hash.
#[cfg(all(windows, not(feature = "goetia-shim")))]
#[skuld::test]
fn dry_run_names_the_hashed_sibling_shim() {
    use sha2::{Digest as _, Sha256};

    let dir = tempfile::tempdir().unwrap();
    write_manifest(dir.path(), "id: frpc\ncommand: [frpc]\n");
    let sibling = Path::new(goetia_bin()).with_file_name("goetia-shim.exe");
    let bytes = std::fs::read(&sibling).unwrap_or_else(|e| panic!("read {}: {e}", sibling.display()));
    let hex: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();

    let (code, out, err) = run_cli(&["daemon", "install", "--dry-run"], dir.path());

    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains(&format!("goetia-shim-{hex}.exe")), "{out}");
}

#[skuld::test]
fn f_flag_accepts_a_directory() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(dir.path(), "id: frpc\ncommand: [frpc]\n");

    // `-f` names the directory itself, not `goetia.yaml` inside it.
    let (code, out, err) = run_cli(
        &["daemon", "install", "--dry-run", "-f", dir.path().to_str().unwrap()],
        dir.path(),
    );

    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("frpc"), "{out}");
}

/// The demonstrations write their manifests through `support::demonstration::Manifest`, whose strings reach
/// the parser's interpolation: a script with `$(...)`, `$((...))` and `$n` comes back from the binary as written.
#[skuld::test]
fn a_demonstration_manifest_keeps_the_dollars_of_a_script() {
    let script = "n=$(cat count); n=$((n + 1)); echo $n \"$$\" ${HOME}";
    let manifest = support::demonstration::Manifest::new(
        "frpc",
        vec![
            std::env::current_exe().unwrap().display().to_string(),
            "-c".to_string(),
            script.to_string(),
        ],
        "* * * * *",
    );
    manifest.write();

    let (code, out, err) = run_cli(
        &["daemon", "show", "-f", manifest.dir().to_str().unwrap()],
        manifest.dir(),
    );

    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let shown: yaml_serde::Value = yaml_serde::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert_eq!(shown["command"][2].as_str(), Some(script), "{out}");
    assert_eq!(shown["schedule"].as_str(), Some("* * * * *"), "{out}");
}

/// A manifest is one daemon, so `install` takes no id: clap refuses it, and no artifact is printed.
#[skuld::test]
fn install_refuses_a_positional_id() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(dir.path(), "id: frpc\ncommand: [frpc]\n");

    let (code, out, err) = run_cli(&["daemon", "install", "--dry-run", "frpc"], dir.path());

    assert_eq!(code, 2, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.is_empty(), "a refused command line prints no artifact: {out}");
}

#[skuld::test]
fn validation_failure_installs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    // An empty `command` fails `resolve()`'s validation outright.
    write_manifest(dir.path(), "id: frpc\ncommand: []\n");

    let (code, out, err) = run_cli(&["daemon", "install"], dir.path());

    assert_eq!(code, 1, "stdout:\n{out}\nstderr:\n{err}");
    assert!(!err.is_empty(), "a validation failure should explain itself on stderr");
}

/// Manifest fields that trip the native backend's advisory on `restart-delay`: launchd's ThrottleInterval rounding,
/// or SCM's clamp of a delay past `SC_ACTION.Delay`. systemd has no advisories, so no Linux test can observe a
/// warning through the CLI.
#[cfg(target_os = "macos")]
const NATIVE_ADVISORY_FIELDS: &str = "restart-delay: 500ms\n";
#[cfg(windows)]
const NATIVE_ADVISORY_FIELDS: &str = "restart: on-failure\nrestart-delay: 60d\n";

#[cfg(any(target_os = "macos", windows))]
#[skuld::test]
fn warnings_are_printed_to_stderr() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(
        dir.path(),
        &format!("id: frpc\ncommand: [frpc]\n{NATIVE_ADVISORY_FIELDS}"),
    );

    let (code, out, err) = run_cli(&["daemon", "show", "-f", "goetia.yaml"], dir.path());

    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.contains("warning:"), "stderr:\n{err}");
    assert!(err.contains("restart-delay"), "stderr:\n{err}");
    assert!(out.contains("frpc"), "stdout:\n{out}");
}

/// The drive letter `path` sits on — the prefix a drive-relative spelling
/// of something under it has to carry. Read from the temp directory rather
/// than hardcoded to `C`, so a runner whose `TEMP` is on another drive
/// still resolves against the directory this test actually wrote to.
#[cfg(windows)]
fn drive_letter(path: &Path) -> char {
    use std::path::{Component, Prefix};
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter as char,
            other => panic!("the temp directory must sit on a lettered drive: {other:?}"),
        },
        other => panic!("an absolute temp directory must start with a prefix: {other:?}"),
    }
}

/// `print_warnings`' id-less arm, end to end. A drive-relative `-f` is the
/// only advisory that belongs to no daemon, so its stderr line must carry
/// no `<id>: ` between `warning: ` and the message. Windows-only: this
/// advisory fires only where `std::path::absolute` leaves a path
/// non-absolute, which is a Windows prefix-without-root property.
#[cfg(windows)]
#[skuld::test]
fn a_manifest_level_warning_prints_with_no_daemon_id() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir(&project).expect("create the manifest directory");
    write_manifest(&project, "id: frpc\ncommand: [frpc.exe]\n");

    // `<drive>:proj`, which `GetFullPathNameW` anchors to that drive's
    // current directory — `dir`, since that is where the child runs.
    let relative = format!("{}:proj", drive_letter(dir.path()));
    let (code, out, err) = run_cli(&["daemon", "show", "-f", &relative], dir.path());

    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let lines: Vec<&str> = err.lines().filter(|l| l.starts_with("warning: ")).collect();
    assert_eq!(lines.len(), 1, "stderr:\n{err}");
    assert!(
        lines[0].starts_with("warning: manifest directory "),
        "a manifest-level warning must not be prefixed with a daemon id: {}",
        lines[0]
    );
}

// backend-specific overrides ==========================================================================================

/// An unknown key under `backend-specific:` is a manifest error, not a
/// silently-ignored typo — `daemon show` fails outright and names the
/// offending key.
#[skuld::test]
fn an_unknown_backend_key_is_a_manifest_error() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(
        dir.path(),
        "id: frpc\ncommand: [frpc]\nbackend-specific:\n  windwos:\n    user: svc\n",
    );

    let (code, out, err) = run_cli(&["daemon", "show", "-f", "goetia.yaml"], dir.path());

    assert_eq!(code, 1, "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.contains("windwos"), "stderr should name the unknown key: {err}");
}

/// The same shape as `warnings_are_printed_to_stderr`, with an unrelated
/// backend override present: a `backend-specific:` block that touches a
/// field the advisory does not read must not duplicate that warning across
/// the all-backends sweep (see `spec::resolve`'s step 4) — stderr still
/// carries exactly one `warning:` line.
#[cfg(any(target_os = "macos", windows))]
#[skuld::test]
fn warnings_still_fire_once_with_backend_overrides_present() {
    let dir = tempfile::tempdir().unwrap();
    write_manifest(
        dir.path(),
        &format!(
            "id: frpc\ncommand: [frpc]\n{NATIVE_ADVISORY_FIELDS}backend-specific:\n  systemd:\n    \
             cwd: /var/lib/frpc\n"
        ),
    );

    let (code, out, err) = run_cli(&["daemon", "show", "-f", "goetia.yaml"], dir.path());

    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    let warning_lines = err.lines().filter(|line| line.contains("warning:")).count();
    assert_eq!(warning_lines, 1, "stderr:\n{err}");
    assert!(err.contains("restart-delay"), "stderr:\n{err}");
    assert!(out.contains("frpc"), "stdout:\n{out}");
}

/// The `.env` gate (`spec::resolve`'s step 2) end to end: a `${VAR}` written only
/// inside `backend-specific.<native>` still resolves from a `.env` beside
/// the manifest. Before the fix, `spec::resolve`'s `.env` gate was computed
/// from the wrong spec and this exited `1` with "no value for" even though
/// the file defining the variable sat in the very directory `-f` named.
#[skuld::test]
fn a_variable_used_only_in_the_native_override_resolves_through_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let native = goetia::spec::BackendKind::native().expect("native() is Some on every CI platform");
    write_manifest(
        dir.path(),
        &format!("id: frpc\ncommand: [frpc]\nbackend-specific:\n  {native}:\n    restart: ${{R}}\n"),
    );
    std::fs::write(dir.path().join(".env"), "R=on-failure\n").expect("write .env fixture");

    let (code, out, err) = run_cli(&["daemon", "show", "-f", "goetia.yaml"], dir.path());

    assert_eq!(code, 0, "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("restart: on-failure"), "stdout:\n{out}");
}

// --json's clap-level carve-out =======================================================================================

/// The published `--json` invariant is over *subcommands*: whenever `--json`
/// is given together with one, stdout is exactly one JSON document.
/// `--help`/`--version` are clap-level — clap short-circuits before
/// `dispatch` is ever called — so they keep printing their own text.
/// Rendering them as JSON would mean pre-scanning `std::env::args()` before
/// parsing; the carve-out is pinned here so it stays deliberate.
#[skuld::test]
fn json_with_version_and_help_is_carved_out() {
    let dir = tempfile::tempdir().unwrap();

    let (version_code, version_out, version_err) = run_cli(&["--json", "--version"], dir.path());
    assert_eq!(version_code, 0, "stdout:\n{version_out}\nstderr:\n{version_err}");
    assert!(version_out.starts_with("goetia "), "stdout:\n{version_out}");
    assert!(
        serde_json::from_str::<serde_json::Value>(&version_out).is_err(),
        "--version must stay plain text:\n{version_out}"
    );

    let (help_code, help_out, help_err) = run_cli(&["--json", "--help"], dir.path());
    assert_eq!(help_code, 0, "stdout:\n{help_out}\nstderr:\n{help_err}");
    assert!(help_out.contains("Usage:"), "stdout:\n{help_out}");
    assert!(
        serde_json::from_str::<serde_json::Value>(&help_out).is_err(),
        "--help must stay plain text:\n{help_out}"
    );
}

/// The third clap-level carve-out, and the one that would otherwise be
/// discovered by a user: `daemon uninstall` requires an id, so clap rejects
/// the command line before `dispatch` exists and stdout stays empty —
/// exactly the empty-string-to-`json.loads` case `--json` exists to remove.
/// Intercepting it would mean re-rendering clap's own diagnostics, so the
/// published invariant is narrowed to subcommands clap accepted (see
/// `cli::dispatch`) and pinned here instead.
#[skuld::test]
fn json_with_a_clap_rejected_command_line_is_carved_out() {
    let dir = tempfile::tempdir().unwrap();

    let (code, out, err) = run_cli(&["--json", "daemon", "uninstall"], dir.path());

    assert_eq!(code, 2, "clap's own usage-error code: stdout:\n{out}\nstderr:\n{err}");
    assert!(out.is_empty(), "stdout:\n{out}");
    assert!(err.contains("Usage:"), "clap must still explain itself: stderr:\n{err}");
}

// Exit-code vocabulary: usage vs. conflict ============================================================================
//
// goetia's own conflict code sits on `5`, never on `2`, precisely so a
// wrapper script that typos a flag or a subcommand cannot mistake clap's
// usage-error code for goetia's conflict code and re-run `install --force`.
// These tests pin both halves of that: `2` stays clap's, unclaimed by
// anything else, and `5` never shows up on a malformed command line.

/// `goetia daemon bogus` (an unknown subcommand) and an unknown global flag
/// both go through clap's own rejection path and exit `2` — clap's default,
/// deliberately left un-overridden by `main.rs`. Pinned so this stays a
/// choice, not an accident nobody checked.
#[skuld::test]
fn a_usage_error_exits_two() {
    let dir = tempfile::tempdir().unwrap();

    let (bogus_code, bogus_out, bogus_err) = run_cli(&["daemon", "bogus"], dir.path());
    assert_eq!(bogus_code, 2, "stdout:\n{bogus_out}\nstderr:\n{bogus_err}");

    let (flag_code, flag_out, flag_err) = run_cli(&["--nosuchflag"], dir.path());
    assert_eq!(flag_code, 2, "stdout:\n{flag_out}\nstderr:\n{flag_err}");
}

/// The collision this task exists to remove: neither malformed invocation
/// above may ever produce `5`, goetia's own conflict code, even though a
/// wrapper script could otherwise mistake one for the other.
#[skuld::test]
fn no_subcommand_returns_the_conflict_code_for_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();

    let (bogus_code, bogus_out, bogus_err) = run_cli(&["daemon", "bogus"], dir.path());
    assert_ne!(bogus_code, 5, "stdout:\n{bogus_out}\nstderr:\n{bogus_err}");

    let (flag_code, flag_out, flag_err) = run_cli(&["--nosuchflag"], dir.path());
    assert_ne!(flag_code, 5, "stdout:\n{flag_out}\nstderr:\n{flag_err}");
}

/// `--help`/`--version` (without `--json`, unlike
/// `json_with_version_and_help_is_carved_out`) still exit `0` with their
/// own text on stdout, unaffected by the conflict code's move.
#[skuld::test]
fn help_and_version_still_exit_zero_on_stdout() {
    let dir = tempfile::tempdir().unwrap();

    let (version_code, version_out, version_err) = run_cli(&["--version"], dir.path());
    assert_eq!(version_code, 0, "stdout:\n{version_out}\nstderr:\n{version_err}");
    assert!(version_out.starts_with("goetia "), "stdout:\n{version_out}");

    let (help_code, help_out, help_err) = run_cli(&["--help"], dir.path());
    assert_eq!(help_code, 0, "stdout:\n{help_out}\nstderr:\n{help_err}");
    assert!(help_out.contains("Usage:"), "stdout:\n{help_out}");
}

// The password of a real account ======================================================================================

/// The binary installing a real user's service with `GOETIA_SERVICE_PASSWORD` unset, stdin not a console and stderr
/// captured refuses it before anything is written, naming the remedies that work: the variable, and a console with
/// stderr not redirected unless `--no-interactive` was given, which neither would change.
#[cfg(windows)]
#[skuld::test]
fn a_real_users_install_without_the_password_or_a_console_names_the_remedies_that_work(
    #[fixture(scm_group)] _group: &Group,
) {
    // Declared first, so the account goes after the service guard.
    let user = support::LocalUserGuard::create_random();
    let id = support::random_test_id();
    let _guard = support::ServiceGuard::new(&id);
    let dir = tempfile::tempdir().unwrap();
    write_manifest(
        dir.path(),
        &format!(
            "id: {id}\ncommand: ['{}']\nprotocol: native\nuser: {}\n",
            support::current_exe_str(),
            user.name()
        ),
    );
    let refusal = format!(
        "service account `{}` needs a password; set GOETIA_SERVICE_PASSWORD and run the command again",
        user.name()
    );

    for (flags, remedy) in [
        (
            &[][..],
            ", or run it from a console without redirecting stderr to be asked for it",
        ),
        (&["--no-interactive"], ""),
    ] {
        let output = Command::new(goetia_bin())
            .args(["daemon", "install"])
            .args(flags)
            .current_dir(dir.path())
            .env_remove("GOETIA_SERVICE_PASSWORD")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap_or_else(|e| panic!("spawn goetia daemon install {flags:?}: {e}"));

        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{flags:?}: {err}");
        let line = format!("{refusal}{remedy}");
        assert!(err.lines().any(|l| l.ends_with(&line)), "{flags:?}: {err}");
        let (code, _, status) = run_cli(&["daemon", "status", &id], dir.path());
        assert_ne!(code, 0, "{flags:?}: nothing was installed: {status}");
        assert!(status.contains("not installed"), "{flags:?}: {status}");
    }
}

/// `goetia daemon install`, on a console with no window, of a service that runs as the user of this test: with
/// `--interactive` it asks for the password, and Ctrl+C stops it with the exit code of a console process ended by
/// Ctrl+C; without a flag it does not wait for a person who cannot see it, and names `--interactive`. Nothing is
/// installed either way.
#[cfg(windows)]
#[skuld::test]
fn ctrl_c_at_the_password_prompt_stops_the_install(#[fixture(scm_group)] _group: &Group) {
    use goetia::testing::console::{ctrl_c, on_its_own_console, open, queue, screen_text};

    on_its_own_console("ctrl_c_at_the_password_prompt_stops_the_install", || {
        let account = support::cmd::run("whoami.exe", &[]).expect_ok().stdout;
        let id = support::random_test_id();
        let _guard = support::ServiceGuard::new(&id);
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            &format!(
                "id: {id}\ncommand: ['{}']\nprotocol: native\nuser: '{}'\n",
                support::current_exe_str(),
                account.trim()
            ),
        );
        let (keys, screen) = (open("CONIN$"), open("CONOUT$"));

        for (flags, code, shown) in [
            (
                &["--interactive"][..],
                0xC000_013A_u32 as i32,
                "Password of service account `",
            ),
            (
                &[],
                1,
                "needs a password; set GOETIA_SERVICE_PASSWORD and run the command again, or run it in a console \
                 window, or with `--interactive`, to be asked for it",
            ),
        ] {
            // Also where nothing is asked: it ends a prompt that opens all the same, which would wait for good.
            queue(&keys, &[ctrl_c()]);

            let status = Command::new(goetia_bin())
                .args(["daemon", "install"])
                .args(flags)
                .current_dir(dir.path())
                .stdin(keys.try_clone().expect("the console's input"))
                .stderr(screen.try_clone().expect("the console's screen"))
                .status()
                .unwrap_or_else(|e| panic!("spawn goetia daemon install {flags:?}: {e}"));

            let text = screen_text(&screen);
            let text = text.trim_end();
            assert_eq!(status.code(), Some(code), "{flags:?}: {status:?}: {text}");
            assert!(text.contains(shown), "{flags:?}: {text}");
            let (code, _, text) = run_cli(&["daemon", "status", &id], dir.path());
            assert_ne!(code, 0, "{flags:?}: nothing was installed: {text}");
            assert!(text.contains("not installed"), "{flags:?}: {text}");
        }
    });
}
