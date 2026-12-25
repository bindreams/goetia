//! A `command[0]` that is not a full path: a bare name is refused, with hints, and a relative path is resolved and
//! `install` says so.

use super::*;

use goetia::spec::BackendKind;

/// The file a spawn of `name` looks for in a directory on this host.
fn program_file(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// An empty file at `dir/name`.
fn file_at(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, "").expect("write a program file");
    path
}

/// A manifest directory and a directory for its `PATH`.
struct Project {
    dir: tempfile::TempDir,
    tools: tempfile::TempDir,
}

impl Project {
    fn new() -> Project {
        Project {
            dir: tempfile::tempdir().expect("make the manifest directory"),
            tools: tempfile::tempdir().expect("make the PATH directory"),
        }
    }

    /// The `env` block whose `PATH` is this project's tools directory, so that no search here reads the test
    /// process's `PATH`.
    fn path_env(&self) -> String {
        format!("env:\n  PATH: '{}'\n", self.tools.path().display())
    }

    fn manifest(&self, yaml: &str) -> PathBuf {
        write_manifest(self.dir.path(), yaml)
    }

    /// `goetia daemon <verb> <flags> -f <manifest>` against `fake`, elevated.
    fn run(&self, verb: &str, flags: &[&str], fake: &Fake) -> (i32, String, String) {
        let manifest = self.dir.path().join("goetia.yaml");
        let manifest = manifest.to_str().expect("a temporary path is UTF-8");
        let mut args = vec!["goetia", "daemon", verb];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["-f", manifest]);
        dispatch_elevated(&args, fake)
    }

    /// Writes `yaml`, installs it, and expects the install to be refused with exactly `stderr` and nothing done.
    #[track_caller]
    fn refused(&self, yaml: &str, stderr: &str) {
        self.manifest(yaml);
        let fake = Fake::new();
        let (code, out, err) = self.run("install", &[], &fake);
        assert_eq!((code, out.as_str(), err.as_str()), (1, "", stderr));
        assert!(fake.list().unwrap().is_empty(), "a refused manifest installs nothing");
    }

    fn manifest_dir_hint(&self) -> String {
        "Hint: `rclone` is found in the manifest directory; write `./rclone` to use a relative path.\n".to_string()
    }

    fn path_hint(&self) -> String {
        path_hint_in(self.tools.path())
    }

    /// A `.env` whose `TOOLS` is the tools directory, followed by `more`.
    fn env_file(&self, more: &str) {
        std::fs::write(
            self.dir.path().join(".env"),
            format!("TOOLS='{}'\n{more}", self.tools.path().display()),
        )
        .expect("write .env");
    }
}

/// The hint naming the `rclone` of `dir` as the one on `PATH`.
fn path_hint_in(dir: &Path) -> String {
    format!(
        "Hint: `rclone` is found on PATH as `{}`; use absolute path to skip lookup.\n",
        dir.join(program_file("rclone")).display()
    )
}

/// A `PATH` value of these elements, in this host's spelling.
fn path_of(elements: [&Path; 2]) -> String {
    let joined = std::env::join_paths(elements).expect("no element holds the separator");
    joined.into_string().expect("the elements are UTF-8")
}

const REFUSED: &str = "[ERROR] Cannot resolve command[0] (`rclone`): PATH lookup is not allowed.\n";

fn native() -> BackendKind {
    BackendKind::native().expect("this host has a backend")
}

/// A backend this host does not run.
fn foreign() -> BackendKind {
    BackendKind::ALL
        .into_iter()
        .find(|backend| *backend != native())
        .expect("there is more than one backend")
}

// The refusal =========================================================================================================

#[skuld::test]
fn a_bare_command_is_refused() {
    let project = Project::new();
    project.refused(&format!("id: frpc\ncommand: [rclone]\n{}", project.path_env()), REFUSED);
}

#[skuld::test]
fn the_refusal_names_the_program_in_the_manifest_directory_and_the_one_on_path() {
    let project = Project::new();
    file_at(project.dir.path(), &program_file("rclone"));
    file_at(project.tools.path(), &program_file("rclone"));
    project.refused(
        &format!("id: frpc\ncommand: [rclone]\n{}", project.path_env()),
        &format!("{REFUSED}{}{}", project.manifest_dir_hint(), project.path_hint()),
    );
}

#[skuld::test]
fn each_hint_stands_without_the_other() {
    let beside = Project::new();
    file_at(beside.dir.path(), &program_file("rclone"));
    beside.refused(
        &format!("id: frpc\ncommand: [rclone]\n{}", beside.path_env()),
        &format!("{REFUSED}{}", beside.manifest_dir_hint()),
    );

    let on_path = Project::new();
    file_at(on_path.tools.path(), &program_file("rclone"));
    on_path.refused(
        &format!("id: frpc\ncommand: [rclone]\n{}", on_path.path_env()),
        &format!("{REFUSED}{}", on_path.path_hint()),
    );
}

#[skuld::test]
fn a_folder_in_the_manifest_directory_is_no_program() {
    let project = Project::new();
    std::fs::create_dir(project.dir.path().join("rclone")).unwrap();
    if !std::env::consts::EXE_SUFFIX.is_empty() {
        std::fs::create_dir(project.dir.path().join(program_file("rclone"))).unwrap();
    }
    project.refused(&format!("id: frpc\ncommand: [rclone]\n{}", project.path_env()), REFUSED);
}

/// A symlink to itself cannot be examined, as a directory on `PATH` or as the file in the manifest directory.
#[cfg(unix)]
#[skuld::test]
fn a_lookup_that_fails_gives_no_hint_and_no_other_error() {
    let project = Project::new();
    let looped = project.dir.path().join("rclone");
    std::os::unix::fs::symlink(&looped, &looped).unwrap();
    project.refused(&format!("id: frpc\ncommand: [rclone]\n{}", project.path_env()), REFUSED);
}

#[cfg(unix)]
#[skuld::test]
fn a_path_entry_that_cannot_be_examined_is_passed_over() {
    let project = Project::new();
    let looped = project.dir.path().join("loop");
    std::os::unix::fs::symlink(&looped, &looped).unwrap();
    file_at(project.tools.path(), "rclone");
    project.refused(
        &format!(
            "id: frpc\ncommand: [rclone]\nenv:\n  PATH: '{}:{}'\n",
            looped.display(),
            project.tools.path().display()
        ),
        &format!("{REFUSED}{}", project.path_hint()),
    );
}

#[skuld::test]
fn a_bare_command_in_this_hosts_override_is_refused_with_hints() {
    let project = Project::new();
    file_at(project.tools.path(), &program_file("rclone"));
    project.refused(
        &format!(
            "id: frpc\ncommand: ['{}']\nbackend-specific:\n  {}:\n    command: [rclone]\n    env:\n      PATH: '{}'\n",
            absolute_program(),
            native(),
            project.tools.path().display()
        ),
        &format!(
            "[ERROR] `frpc`: backend-specific.{}: cannot resolve command[0] (`rclone`): PATH lookup is not \
             allowed.\n{}",
            native(),
            project.path_hint()
        ),
    );
}

/// Another platform's name means nothing to this host, so nothing is looked for.
#[skuld::test]
fn a_bare_command_in_another_hosts_override_is_refused_without_hints() {
    let project = Project::new();
    file_at(project.dir.path(), &program_file("rclone"));
    file_at(project.tools.path(), &program_file("rclone"));
    project.refused(
        &format!(
            "id: frpc\ncommand: ['{}']\n{}backend-specific:\n  {}:\n    command: [rclone]\n",
            absolute_program(),
            project.path_env(),
            foreign()
        ),
        &format!(
            "[ERROR] `frpc`: backend-specific.{}: cannot resolve command[0] (`rclone`): PATH lookup is not allowed.\n",
            foreign()
        ),
    );
}

/// The other platforms run the base's command, so this host's files say nothing about it.
#[skuld::test]
fn a_bare_base_command_that_this_hosts_block_replaces_is_refused_without_hints() {
    let project = Project::new();
    file_at(project.dir.path(), &program_file("rclone"));
    file_at(project.tools.path(), &program_file("rclone"));
    project.refused(
        &format!(
            "id: frpc\ncommand: [rclone]\n{}backend-specific:\n  {}:\n    command: ['{}']\n",
            project.path_env(),
            native(),
            absolute_program()
        ),
        REFUSED,
    );
}

/// What a hint says to write is manifest text: the name as the manifest has it, not as it is after substitution.
#[skuld::test]
fn the_manifest_directory_hint_can_be_written_as_it_is() {
    for (written, dotenv) in [("a$$b", ""), ("${PROG}", "PROG='a$b'\n"), ("${PROG}$$b", "PROG=a\n")] {
        let project = Project::new();
        file_at(project.dir.path(), &program_file("a$b"));
        project.env_file(dotenv);
        let yaml = |command: &str| format!("id: frpc\ncommand: ['{command}']\n{}", project.path_env());

        project.manifest(&yaml(written));
        let (code, _, err) = project.run("install", &[], &Fake::new());
        assert_eq!(code, 1, "{err}");
        let hint =
            format!("Hint: `a$b` is found in the manifest directory; write `./{written}` to use a relative path.\n");
        assert!(err.ends_with(&hint), "{written}: {err}");

        project.manifest(&yaml(&format!("./{written}")));
        let (code, _, err) = project.run("install", &[], &Fake::new());
        assert_eq!(code, 0, "{written}: {err}");
    }
}

#[skuld::test]
fn a_bare_command_from_env_file_says_so_and_searches_the_substituted_path() {
    let project = Project::new();
    file_at(project.tools.path(), &program_file("rclone"));
    project.env_file("PROG=rclone\n");
    project.refused(
        "id: frpc\ncommand: ['${PROG}']\nenv:\n  PATH: '${TOOLS}'\n",
        &format!(
            "[ERROR] `frpc`: after substituting from .env: cannot resolve command[0] (`rclone`): PATH lookup is not \
             allowed.\n{}",
            project.path_hint()
        ),
    );
}

#[skuld::test]
fn a_bare_command_from_env_file_in_this_hosts_override_names_both() {
    let project = Project::new();
    std::fs::write(project.dir.path().join(".env"), "PROG=rclone\n").unwrap();
    project.refused(
        &format!(
            "id: frpc\ncommand: ['{}']\n{}backend-specific:\n  {}:\n    command: ['${{PROG}}']\n",
            absolute_program(),
            project.path_env(),
            native()
        ),
        &format!(
            "[ERROR] `frpc`: backend-specific.{}: after substituting from .env: cannot resolve command[0] \
             (`rclone`): PATH lookup is not allowed.\n",
            native()
        ),
    );
}

// The PATH searched ===================================================================================================

// Whichever pass refuses the name, the `PATH` hint is about the one the daemon would have on this host.

#[skuld::test]
fn the_first_program_on_the_substituted_path_is_named() {
    let project = Project::new();
    let later = tempfile::tempdir().unwrap();
    file_at(project.tools.path(), &program_file("rclone"));
    file_at(later.path(), &program_file("rclone"));
    project.env_file("");
    project.refused(
        &format!(
            "id: frpc\ncommand: [rclone]\nenv:\n  PATH: '{}'\n",
            path_of([Path::new("${TOOLS}"), later.path()])
        ),
        &format!("{REFUSED}{}", project.path_hint()),
    );
}

#[skuld::test]
fn a_path_that_is_one_variable_is_searched() {
    let project = Project::new();
    file_at(project.tools.path(), &program_file("rclone"));
    project.env_file("");
    project.refused(
        "id: frpc\ncommand: [rclone]\nenv:\n  PATH: '${TOOLS}'\n",
        &format!("{REFUSED}{}", project.path_hint()),
    );
}

/// On the pass before substitution, and on the one after it, which must not substitute a second time.
#[skuld::test]
fn a_dollar_escape_in_path_is_one_dollar() {
    let project = Project::new();
    let dir = project.tools.path().join("a$b");
    std::fs::create_dir(&dir).unwrap();
    file_at(&dir, &program_file("rclone"));
    let env = format!("env:\n  PATH: '{}'\n", project.tools.path().join("a$$b").display());
    project.refused(
        &format!("id: frpc\ncommand: [rclone]\n{env}"),
        &format!("{REFUSED}{}", path_hint_in(&dir)),
    );

    project.env_file("PROG=rclone\n");
    project.refused(
        &format!("id: frpc\ncommand: ['${{PROG}}']\n{env}"),
        &format!(
            "[ERROR] `frpc`: after substituting from .env: cannot resolve command[0] (`rclone`): PATH lookup is not \
             allowed.\n{}",
            path_hint_in(&dir)
        ),
    );
}

#[skuld::test]
fn a_bare_base_command_searches_the_path_of_this_hosts_block() {
    let project = Project::new();
    let of_base = tempfile::tempdir().unwrap();
    file_at(of_base.path(), &program_file("rclone"));
    file_at(project.tools.path(), &program_file("rclone"));
    project.env_file("");
    project.refused(
        &format!(
            "id: frpc\ncommand: [rclone]\nenv:\n  PATH: '{}'\nbackend-specific:\n  {}:\n    env:\n      PATH: '${{TOOLS}}'\n",
            of_base.path().display(),
            native()
        ),
        &format!("{REFUSED}{}", project.path_hint()),
    );
}

#[skuld::test]
fn a_bare_command_in_this_hosts_block_searches_its_substituted_path() {
    let project = Project::new();
    file_at(project.tools.path(), &program_file("rclone"));
    project.env_file("");
    project.refused(
        &format!(
            "id: frpc\ncommand: ['{}']\nbackend-specific:\n  {}:\n    command: [rclone]\n    env:\n      PATH: '${{TOOLS}}'\n",
            absolute_program(),
            native()
        ),
        &format!(
            "[ERROR] `frpc`: backend-specific.{}: cannot resolve command[0] (`rclone`): PATH lookup is not \
             allowed.\n{}",
            native(),
            project.path_hint()
        ),
    );
}

#[skuld::test]
fn the_path_of_another_hosts_block_is_not_searched() {
    let project = Project::new();
    let of_foreign = tempfile::tempdir().unwrap();
    file_at(of_foreign.path(), &program_file("rclone"));
    file_at(project.tools.path(), &program_file("rclone"));
    project.refused(
        &format!(
            "id: frpc\ncommand: [rclone]\n{}backend-specific:\n  {}:\n    env:\n      PATH: '{}'\n",
            project.path_env(),
            foreign(),
            of_foreign.path().display()
        ),
        &format!("{REFUSED}{}", project.path_hint()),
    );
}

/// The rest of such a `PATH` is not searched: the daemon never gets it. A variable missing elsewhere in `env` costs no
/// hint.
#[skuld::test]
fn a_path_that_does_not_substitute_gives_no_path_hint() {
    let missing = Project::new();
    file_at(missing.dir.path(), &program_file("rclone"));
    file_at(missing.tools.path(), &program_file("rclone"));
    missing.refused(
        &format!(
            "id: frpc\ncommand: [rclone]\nenv:\n  PATH: '{}'\n",
            path_of([Path::new("${NOPE}"), missing.tools.path()])
        ),
        &format!("{REFUSED}{}", missing.manifest_dir_hint()),
    );

    let elsewhere = Project::new();
    file_at(elsewhere.tools.path(), &program_file("rclone"));
    elsewhere.refused(
        &format!(
            "id: frpc\ncommand: [rclone]\n{}  OTHER: '${{NOPE}}'\n",
            elsewhere.path_env()
        ),
        &format!("{REFUSED}{}", elsewhere.path_hint()),
    );
}

// The normalisation ===================================================================================================

/// The line `install` prints for a `command[0]` it wrote back as other text.
fn info(written: &str, resolved: &Path) -> String {
    format!(
        "[INFO] Normalized command[0] from \"{written}\" to \"{}\"\n",
        resolved.display()
    )
}

#[skuld::test]
fn install_reports_the_path_it_resolved_also_when_nothing_changes() {
    let project = Project::new();
    project.manifest("id: frpc\ncommand: [bin/frpc]\n");
    let line = info("bin/frpc", &project.dir.path().join("bin").join("frpc"));
    let fake = Fake::new();

    for outcome in ["frpc: created\n", "frpc: up to date\n"] {
        let (code, out, err) = project.run("install", &[], &fake);
        assert_eq!((code, out.as_str(), err.as_str()), (0, outcome, line.as_str()));
    }
}

#[skuld::test]
fn a_dry_run_reports_the_path_it_resolved() {
    let project = Project::new();
    project.manifest("id: frpc\ncommand: [bin/frpc]\n");
    let (code, _, err) = dispatch_get_manager(
        &[
            "goetia",
            "daemon",
            "install",
            "--dry-run",
            "-f",
            project.dir.path().to_str().unwrap(),
        ],
        &|| panic!("a dry run asks for no manager"),
        &never_elevated,
        &fixed_host,
    );
    assert_eq!(
        (code, err),
        (0, info("bin/frpc", &project.dir.path().join("bin").join("frpc")))
    );
}

#[skuld::test]
fn an_absolute_path_is_not_reported() {
    let project = Project::new();
    project.manifest(&format!("id: frpc\ncommand: ['{}']\n", absolute_program()));
    let (code, _, err) = project.run("install", &[], &Fake::new());
    assert_eq!((code, err.as_str()), (0, ""));
}

#[skuld::test]
fn only_install_reports_the_path_it_resolved() {
    let project = Project::new();
    project.manifest("id: frpc\ncommand: [bin/frpc]\n");
    let fake = Fake::new();
    // `diff` exits with 3 for a daemon that is not installed.
    for (verb, expected) in [("diff", 3), ("show", 0)] {
        let (code, _, err) = project.run(verb, &[], &fake);
        assert_eq!(code, expected, "{verb}: {err}");
        assert!(!err.contains("[INFO]"), "{verb}: {err}");
    }
}

/// The line compares the path with the text after substitution: `.env` is what the manifest asked for.
#[skuld::test]
fn the_written_path_is_the_text_after_substitution() {
    let project = Project::new();
    project.manifest("id: frpc\ncommand: ['${BIN}']\n");

    std::fs::write(project.dir.path().join(".env"), "BIN=bin/frpc\n").unwrap();
    let (_, _, err) = project.run("install", &[], &Fake::new());
    assert_eq!(err, info("bin/frpc", &project.dir.path().join("bin").join("frpc")));

    std::fs::write(
        project.dir.path().join(".env"),
        format!("BIN='{}'\n", absolute_program()),
    )
    .unwrap();
    let (code, _, err) = project.run("install", &[], &Fake::new());
    assert_eq!((code, err.as_str()), (0, ""));
}

/// `\` separates paths on Windows, so `bin\frpc` is not refused; on macOS it is one file name, joined as such.
#[cfg(target_os = "macos")]
#[skuld::test]
fn a_backslash_path_is_joined_and_reported_on_macos() {
    let project = Project::new();
    project.manifest("id: frpc\ncommand: ['bin\\frpc']\n");
    let (code, _, err) = project.run("install", &[], &Fake::new());
    assert_eq!(
        (code, err),
        (0, info(r"bin\frpc", &project.dir.path().join(r"bin\frpc")))
    );
}

/// A root-relative path gains the manifest directory's drive, and a drive-relative one the drive's current
/// directory.
#[cfg(windows)]
#[skuld::test]
fn windows_paths_that_lack_a_drive_or_a_root_are_reported() {
    let project = Project::new();
    let drive: String = project.dir.path().to_str().unwrap().chars().take(2).collect();

    project.manifest("id: frpc\ncommand: ['\\tool']\n");
    let (code, _, err) = project.run("install", &[], &Fake::new());
    assert_eq!(
        (code, err),
        (0, info(r"\tool", &PathBuf::from(format!(r"{drive}\tool"))))
    );

    let written = format!("{drive}tool");
    project.manifest(&format!("id: frpc\ncommand: ['{written}']\n"));
    let (code, _, err) = project.run("install", &[], &Fake::new());
    let resolved = std::path::absolute(&written).unwrap();
    assert_eq!(code, 0, "{err}");
    assert!(err.ends_with(&info(&written, &resolved)), "{err}");
    assert!(
        err.starts_with("[WARNING] `frpc`: "),
        "the drive-relative warning stays: {err}"
    );
}
