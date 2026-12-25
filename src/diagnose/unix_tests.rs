use std::fs;

use nix::sys::stat::Mode;
use skuld::temp_dir;

use super::*;

/// Writes `text` to `dir`'s file `name`, with `mode`.
fn file(dir: &Path, name: &str, text: &str, mode: u32) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    path
}

fn read(program: &Path, cwd: Option<&Path>) -> Option<Finding> {
    super::program(&[program.to_path_buf()], &Cwd::used(cwd, cwd))
}

#[skuld::test]
fn a_program_is_read_as_the_kernel_reads_it(#[fixture(temp_dir)] dir: &Path) {
    let gone = dir.join("gone");
    let below_a_file = file(dir, "file", "", 0o755).join("program");
    let fifo = dir.join("fifo");
    nix::unistd::mkfifo(&fifo, Mode::from_bits_truncate(0o755)).unwrap();
    let plain = file(dir, "plain", "#!/bin/sh\n", 0o644);
    let one_bit = file(dir, "one-bit", "#!/bin/sh\n", 0o601);
    let text = file(dir, "text", "exit 0\n", 0o755);
    let path = Path::to_path_buf;
    for (program, finding) in [
        (&gone, Some(Finding::ProgramMissing { path: path(&gone) })),
        (
            &below_a_file,
            Some(Finding::ProgramMissing {
                path: path(&below_a_file),
            }),
        ),
        (&path(dir), Some(Finding::NotAFile { path: path(dir) })),
        (&fifo, Some(Finding::NotAFile { path: path(&fifo) })),
        (&plain, Some(Finding::NotExecutable { path: path(&plain) })),
        (&one_bit, None),
        (&text, None),
    ] {
        assert_eq!(read(program, None), finding, "{}", program.display());
    }
}

/// `text` as a program, and the interpreter that is found wrong in it: its name, and whether it is missing.
type Case = (String, Option<(String, bool)>);

#[track_caller]
fn assert_read(dir: &Path, cases: impl IntoIterator<Item = Case>) {
    for (text, expected) in cases {
        let program = file(dir, "program", &text, 0o755);
        let finding = expected.map(|(interpreter, missing)| {
            let (program, interpreter) = (program.clone(), PathBuf::from(interpreter));
            if missing {
                Finding::InterpreterMissing { program, interpreter }
            } else {
                Finding::InterpreterNotExecutable { program, interpreter }
            }
        });
        assert_eq!(read(&program, Some(dir)), finding, "{text:?}");
    }
}

fn missing(line: String, named: String) -> Case {
    (line, Some((named, true)))
}

fn fine(line: String) -> Case {
    (line, None)
}

/// The interpreter is what stands between `#!` and the first space, tab or line's end, and is relative to the
/// directory the program starts in.
#[skuld::test]
fn an_interpreter_is_read_as_the_kernel_reads_it(#[fixture(temp_dir)] dir: &Path) {
    file(dir, "runs", "", 0o755);
    file(dir, "not-executable", "", 0o644);
    fs::create_dir(dir.join("directory")).unwrap();
    let here = dir.display();
    let long = format!("/{}", "a/".repeat(300));

    let refused = |line: String, named: String| (line, Some((named, false)));
    let cases = [
        missing(format!("#!{here}/gone\n"), format!("{here}/gone")),
        missing(format!("#! \t{here}/gone\n"), format!("{here}/gone")),
        missing(format!("#!{here}/gone -x y\n"), format!("{here}/gone")),
        missing(format!("#!{here}/gone\t-x\n"), format!("{here}/gone")),
        // A script with Windows line ends: the file `runs` exists, and `runs\r` does not.
        missing(format!("#!{here}/runs\r\n"), format!("{here}/runs\r")),
        missing("#!gone\n".to_string(), "gone".to_string()),
        refused(format!("#!{here}/not-executable\n"), format!("{here}/not-executable")),
        refused(format!("#!{here}/directory\n"), format!("{here}/directory")),
        refused("#!not-executable\n".to_string(), "not-executable".to_string()),
        fine(format!("#!{here}/runs\n")),
        fine("#!runs -x\n".to_string()),
        fine("#!\n".to_string()),
        fine(format!("{here}/gone\n")),
        // Cut off where the kernel stops reading: this is not the whole path.
        fine(format!("#!{long}\n")),
    ];
    assert_read(dir, cases);
}

/// XNU reads 512 bytes, ends the line at a `#` too, and refuses a line whose end it does not see.
#[cfg(target_os = "macos")]
#[skuld::test]
fn a_script_is_read_as_xnu_reads_it(#[fixture(temp_dir)] dir: &Path) {
    file(dir, "runs", "", 0o755);
    let here = dir.display();
    let gone = format!("{here}/gone");
    let long = format!("/{}", "a/".repeat(200));
    let line_of = |bytes: usize| format!("{:x<bytes$}\n", format!("#!{gone} "));
    let cases = [
        missing(format!("#!{long}\n"), long),
        missing(format!("#!{gone}#x\n"), gone.clone()),
        missing(format!("#!{gone} #x\n"), gone.clone()),
        missing(format!("#!{gone}#"), gone.clone()),
        missing(line_of(511), gone.clone()),
        fine(line_of(512)),
        fine(format!("#!{here}/runs#x\n")),
        fine(format!("#!#{gone}\n")),
        fine(format!("#!{gone}")),
    ];
    assert_read(dir, cases);
}

/// Linux reads 256 bytes, takes a `#` as part of the name, and needs no line's end after a name it sees the end of.
#[cfg(target_os = "linux")]
#[skuld::test]
fn a_script_is_read_as_linux_reads_it(#[fixture(temp_dir)] dir: &Path) {
    file(dir, "runs", "", 0o755);
    let here = dir.display();
    let gone = format!("{here}/gone");
    let cases = [
        missing(format!("#!{gone}"), gone.clone()),
        missing(format!("#!{here}/runs#x\n"), format!("{here}/runs#x")),
        missing(format!("#!{gone} {}\n", "x".repeat(300)), gone.clone()),
        fine(format!("#!/{}\n", "a/".repeat(130))),
    ];
    assert_read(dir, cases);
}

/// With no `cwd` a daemon starts in the root directory.
#[skuld::test]
fn a_relative_interpreter_is_looked_for_in_the_root_directory_with_no_cwd(#[fixture(temp_dir)] dir: &Path) {
    let program = file(dir, "program", "#!bin/sh\n", 0o755);
    assert_eq!(read(&program, None), None);
    assert!(read(&program, Some(dir)).is_some());
}

/// A refused look says nothing of what is there. Root is refused nothing here, so a run as root expects a finding for
/// each.
#[skuld::test]
fn a_check_that_fails_finds_nothing(#[fixture(temp_dir)] dir: &Path) {
    /// Gives the directory its permissions back, so that it can be removed.
    struct Searchable<'a>(&'a Path);
    impl Drop for Searchable<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
        }
    }
    let closed = dir.join("closed");
    fs::create_dir(&closed).unwrap();
    let hidden = file(&closed, "hidden", "", 0o644);
    let unreadable = file(dir, "unreadable", "#!/nonexistent/sh\n", 0o111);
    let script = file(dir, "script", &format!("#!{}\n", hidden.display()), 0o755);
    let _open_again = Searchable(&closed);
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();

    let gone = closed.join("gone");
    let programs = [&hidden, &gone, &unreadable, &script].map(|program| read(program, None));
    let formats = [&hidden, &gone].map(|program| super::super::format(std::slice::from_ref(program)));
    let cwd = super::super::directory(&gone);

    let found: Vec<_> = programs.into_iter().chain(formats).chain([cwd]).collect();
    if nix::unistd::geteuid().is_root() {
        assert!(found.iter().all(Option::is_some), "{found:?}");
    } else {
        assert!(found.iter().all(Option::is_none), "{found:?}");
    }
}

/// The manager ran the program in a directory that is not the spec's.
#[skuld::test]
fn only_an_absolute_interpreter_is_looked_for_where_the_cwd_is_another(#[fixture(temp_dir)] dir: &Path) {
    for (named, missing) in [("/nonexistent/sh", true), ("nonexistent/sh", false)] {
        let program = file(dir, "program", &format!("#!{named}\n"), 0o755);
        assert_eq!(
            super::program(std::slice::from_ref(&program), &Cwd::Other),
            missing.then(|| Finding::InterpreterMissing {
                program,
                interpreter: named.into()
            }),
            "{named}"
        );
    }
}
