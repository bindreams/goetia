//! `unreferenced` on every host, over stated paths. The Windows-only tests read temp directories
//! the test made and nothing else.

use std::path::{Path, PathBuf};

use super::*;
use crate::backend::scm::test_support::SHIM_HEX;

const HEX_B: &str = "cb7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

fn current(dir: &str, hex: &str) -> PathBuf {
    PathBuf::from(format!("{dir}/goetia-shim-{hex}.exe"))
}

fn aside(dir: &str, hex: &str) -> PathBuf {
    PathBuf::from(format!("{dir}/goetia-shim-{hex}.k3j9.stale.exe"))
}

#[skuld::test]
fn unreferenced_keeps_referenced_case_insensitively() {
    let files = [current("/p/Goetia", SHIM_HEX), current("/p/Goetia", HEX_B)];
    let referenced = [PathBuf::from(format!(
        "/P/GOETIA/GOETIA-SHIM-{}.EXE",
        SHIM_HEX.to_uppercase()
    ))];

    assert_eq!(unreferenced(&files, &referenced), vec![current("/p/Goetia", HEX_B)]);
}

#[skuld::test]
fn unreferenced_matches_stale_aside_files() {
    let files = [aside("/p", SHIM_HEX), current("/p", SHIM_HEX)];

    assert_eq!(
        unreferenced(&files, &[]),
        vec![aside("/p", SHIM_HEX), current("/p", SHIM_HEX)]
    );
    // A renamed-aside file a running process has as its image is as referenced as any other.
    assert_eq!(
        unreferenced(&files, &[aside("/p", SHIM_HEX)]),
        vec![current("/p", SHIM_HEX)]
    );
}

#[skuld::test]
fn unreferenced_ignores_other_files() {
    let files = [
        PathBuf::from("/p/goetia-shim.exe"),
        PathBuf::from("/p/notes.txt"),
        PathBuf::from(format!("/p/goetia-shim-{SHIM_HEX}.exe.bak")),
        current("/p", SHIM_HEX),
    ];

    assert_eq!(unreferenced(&files, &[]), vec![current("/p", SHIM_HEX)]);
}

/// A process that could not be opened is known by its file name alone, which references every file of
/// that name, whatever its folder.
#[skuld::test]
fn unreferenced_keeps_every_file_of_a_referenced_bare_name() {
    let files = [current("/a", SHIM_HEX), current("/b", SHIM_HEX), current("/a", HEX_B)];
    let referenced = [PathBuf::from(format!("GOETIA-SHIM-{SHIM_HEX}.exe"))];

    assert_eq!(unreferenced(&files, &referenced), vec![current("/a", HEX_B)]);
}

/// What SCM starts for `"C:\Program Files\Goetia\a.exe" -k x` is the quoted part alone.
#[skuld::test]
fn a_quoted_image_path_names_its_quoted_part() {
    assert_eq!(
        host_candidates(r#""C:\Program Files\Goetia\a.exe" -k x"#),
        [r"C:\Program Files\Goetia\a.exe"]
    );
    assert_eq!(
        host_candidates(r#""C:\a b\c.exe"#),
        [r"C:\a b\c.exe"],
        "an unterminated quote runs to the end"
    );
}

/// SCM tries each space as the end of the path, so an unquoted path with spaces may be any of these.
#[skuld::test]
fn an_unquoted_image_path_names_every_prefix_that_ends_before_a_space_and_the_whole() {
    assert_eq!(
        host_candidates(r"C:\Program Files\Goetia\a.exe -k x"),
        [
            r"C:\Program",
            r"C:\Program.exe",
            r"C:\Program Files\Goetia\a.exe",
            r"C:\Program Files\Goetia\a.exe -k",
            r"C:\Program Files\Goetia\a.exe -k x",
        ]
    );
}

#[skuld::test]
fn an_unquoted_image_path_without_spaces_names_itself() {
    assert_eq!(host_candidates(r"C:\a\b.exe"), [r"C:\a\b.exe"]);
    assert_eq!(host_candidates("  "), Vec::<String>::new());
    assert_eq!(host_candidates(""), Vec::<String>::new());
}

/// `CreateProcess` appends `.exe` to an executable path with no extension.
#[skuld::test]
fn a_candidate_with_no_extension_is_also_named_with_exe() {
    assert_eq!(
        host_candidates(r"C:\a\goetia-shim-x"),
        [r"C:\a\goetia-shim-x", r"C:\a\goetia-shim-x.exe"]
    );
    assert_eq!(host_candidates(r"C:\a\b.exe"), [r"C:\a\b.exe"]);
}

fn shim_name(hex: &str) -> String {
    format!("goetia-shim-{hex}.exe")
}

/// A registration with a `%VAR%` in it is also known by its file name, since the expansion here may
/// not be the one SCM makes, and may have failed.
#[skuld::test]
fn an_image_path_with_a_variable_also_references_by_file_name() {
    let raw = format!(r"%ProgramFiles%\Goetia\{}", shim_name(SHIM_HEX));
    let expanded = format!(r"C:\Program Files\Goetia\{}", shim_name(SHIM_HEX));

    let references = image_references(&raw, &expanded);

    assert!(references.contains(&expanded), "{references:?}");
    assert!(references.contains(&shim_name(SHIM_HEX)), "by name: {references:?}");
}

#[skuld::test]
fn an_expansion_that_changed_nothing_still_references_by_file_name() {
    let raw = format!(r"%Unset%\{}", shim_name(SHIM_HEX));

    assert!(image_references(&raw, &raw).contains(&shim_name(SHIM_HEX)));
}

#[skuld::test]
fn an_extensionless_image_path_with_a_variable_references_the_name_with_exe() {
    let raw = format!(r"%ProgramFiles%\Goetia\goetia-shim-{SHIM_HEX}");

    assert!(image_references(&raw, &raw).contains(&shim_name(SHIM_HEX)));
}

#[skuld::test]
fn an_image_path_without_a_variable_is_not_a_name() {
    let path = format!(r"C:\Goetia\{}", shim_name(SHIM_HEX));

    assert_eq!(image_references(&path, &path), [path]);
}

#[skuld::test]
fn only_shim_file_names_are_referenced_by_name() {
    assert_eq!(
        image_references(
            r"%SystemRoot%\system32\svchost.exe -k x",
            r"C:\Windows\system32\svchost.exe -k x"
        )
        .iter()
        .filter(|reference| !reference.contains('\\'))
        .count(),
        0
    );
}

// What a service marked for deletion references -----------------------------------------------------------------------

/// SCM can still be starting a service that is marked for deletion, before any process runs its file, so the service
/// references the file until SCM says that it has stopped or is gone. One whose state cannot be read references it too.
/// The state of a service that is not marked is not asked for.
#[skuld::test]
fn a_marked_service_references_its_image_until_it_has_stopped() {
    type IsDead = fn() -> Result<bool>;
    let rows: [(&str, bool, IsDead, bool); 4] = [
        ("not marked", false, || panic!("the state was read"), true),
        ("marked, not stopped", true, || Ok(false), true),
        ("marked, stopped or gone", true, || Ok(true), false),
        (
            "marked, state unreadable",
            true,
            || Err(denied("query the status")),
            true,
        ),
    ];
    for (what, marked, is_dead, references) in rows {
        let command_line = "C:/a.exe".to_string();
        let read = RegistryReadOutcome::Read(Some(RegisteredImage { command_line, marked }));

        let RegistryReadOutcome::Read(image) = referenced_image(read, is_dead) else {
            panic!("{what}: the service was read, and is not gone");
        };

        assert_eq!(image, references.then(|| "C:/a.exe".to_string()), "{what}");
    }
}

// An image path whose registry key cannot be read ---------------------------------------------------------------------

fn denied(what: &str) -> Error {
    Error::os(what.to_string(), std::io::Error::other("Access is denied."))
}

#[skuld::test]
fn an_image_read_from_the_registry_does_not_ask_scm() {
    let image = image_of(
        "frpc",
        Ok(RegistryReadOutcome::Read(Some("C:/a.exe".to_string()))),
        || panic!("SCM was asked"),
    );

    assert_eq!(image.unwrap(), Some("C:/a.exe".to_string()));
}

#[skuld::test]
fn a_service_with_no_image_in_the_registry_is_not_asked_of_scm_either() {
    assert_eq!(
        image_of("frpc", Ok(RegistryReadOutcome::Read(None)), || panic!("SCM was asked")).unwrap(),
        None
    );
}

#[skuld::test]
fn a_key_that_cannot_be_read_is_read_through_scm() {
    let image = image_of("frpc", Err(denied("open the key")), || Ok(Some("C:/b.exe".to_string())));

    assert_eq!(image.unwrap(), Some("C:/b.exe".to_string()));
}

#[skuld::test]
fn a_service_scm_has_no_image_for_is_none_when_the_key_cannot_be_read() {
    assert_eq!(
        image_of("frpc", Err(denied("open the key")), || Ok(None)).unwrap(),
        None
    );
}

/// A key the registry says is gone is not taken as the service gone: the registry's word is not
/// SCM's, which may still have a service there that starts its image.
#[skuld::test]
fn a_service_the_registry_says_is_gone_but_scm_has_is_scms_image() {
    let image = image_of("frpc", Ok(RegistryReadOutcome::ServiceGone), || {
        Ok(Some("C:/b.exe".to_string()))
    });

    assert_eq!(image.unwrap(), Some("C:/b.exe".to_string()));
}

#[skuld::test]
fn a_service_the_registry_says_is_gone_is_gone_when_scm_says_so() {
    assert_eq!(
        image_of("frpc", Ok(RegistryReadOutcome::ServiceGone), || Ok(None)).unwrap(),
        None
    );
}

#[skuld::test]
fn a_service_the_registry_says_is_gone_and_scm_cannot_read_is_an_error_naming_the_service() {
    let error = image_of("frpc", Ok(RegistryReadOutcome::ServiceGone), || {
        Err(denied("query the service"))
    })
    .unwrap_err();

    let said = error.report().to_string();
    assert!(said.contains("`frpc`") && said.contains("query the service"), "{said}");
    assert!(said.contains("SERVICE_QUERY_CONFIG"), "{said}");
}

#[skuld::test]
fn when_both_fail_the_error_names_the_service_and_says_who_can_fix_it() {
    let error = image_of("frpc", Err(denied("open the key")), || Err(denied("query the service"))).unwrap_err();

    let said = error.report().to_string();
    assert!(said.contains("`frpc`"), "{said}");
    assert!(said.contains("administrator"), "{said}");
    assert!(
        said.contains("open the key") && said.contains("query the service"),
        "{said}"
    );
}

/// The sentence is true whether the registry key failed or said the service is gone: either way it
/// gave no image, and SCM could not either.
#[skuld::test]
fn the_error_says_neither_scm_nor_the_registry_key_gave_the_image() {
    let sentence = "could not read which program the service `frpc` runs, from SCM or from its registry key";
    let failed = image_of("frpc", Err(denied("open the key")), || Err(denied("query the service"))).unwrap_err();
    let gone = image_of("frpc", Ok(RegistryReadOutcome::ServiceGone), || {
        Err(denied("query the service"))
    })
    .unwrap_err();

    assert_eq!(failed.to_string(), sentence);
    assert_eq!(gone.to_string(), sentence);
}

/// The registry read and the SCM read are told apart, and the advice fits whichever failed: SCM may
/// have failed for a reason making the key readable does not touch.
#[skuld::test]
fn when_both_fail_each_cause_is_labelled_and_either_fix_is_named() {
    let error = image_of("frpc", Err(denied("open the key")), || Err(denied("query the service"))).unwrap_err();

    let said = error.report().to_string();
    let key = said.find("its registry key: ").expect("the registry cause is labelled");
    let scm = said.find("SCM: ").expect("the SCM cause is labelled");
    assert!(
        said[key..scm.max(key)].contains("open the key") && said[scm..].contains("query the service"),
        "{said}"
    );
    assert!(said.contains("registry key readable"), "{said}");
    assert!(said.contains("SERVICE_QUERY_CONFIG"), "{said}");
}

/// The advice follows the failures it is about: it is the error's remedy, which `report` prints last.
#[skuld::test]
fn the_advice_to_make_the_key_readable_follows_both_causes() {
    let error = image_of("frpc", Err(denied("open the key")), || Err(denied("query the service"))).unwrap_err();

    assert!(
        crate::error::error_tests::hints(&error)
            .concat()
            .contains("administrator"),
        "{error:?}"
    );
    let said = error.report().to_string();
    assert!(
        said.find("query the service").unwrap() < said.find("administrator").unwrap(),
        "{said}"
    );
}

// What an uninstall says it left behind -------------------------------------------------------------------------------

fn failure(path: &str) -> SweepFailure {
    SweepFailure {
        error: Box::new(Error::os_at("delete", path, std::io::Error::other("in use"))),
        not_deleted: vec![PathBuf::from(path)],
    }
}

#[skuld::test]
fn failures_fold_in_order_with_the_files_they_could_not_delete() {
    let read = SweepFailure::from(Error::os_at("read", "/p", std::io::Error::other("denied")));

    let all = SweepFailure::all([failure("/p/a.exe"), read, failure("/q/b.exe")]).expect("three failures");

    assert_eq!(
        all.not_deleted,
        vec![PathBuf::from("/p/a.exe"), PathBuf::from("/q/b.exe")]
    );
    let said = all.error.report().to_string();
    let (a, read, b) = (
        said.find("/p/a.exe").unwrap(),
        said.find("read").unwrap(),
        said.find("/q/b.exe").unwrap(),
    );
    assert!(a < read && read < b, "{said}");
}

#[skuld::test]
fn no_failure_is_none() {
    assert!(SweepFailure::all([]).is_none());
}

#[skuld::test]
fn a_failure_from_an_error_names_no_file() {
    let failure = SweepFailure::from(Error::os("wait for a process", std::io::Error::other("x")));

    assert!(failure.not_deleted.is_empty());
}

const FAILED: &str = "`frpc` was deleted, but the shim files it used were not cleaned up";
const NEXT: &str = "the next install or uninstall of a manager whose provider uses that folder removes";
const RETRY_ALL: &str =
    "Run `goetia daemon uninstall frpc` again to retry what is in the folder this program's shim provider uses";

fn left(provider: Option<&str>, second_folder: &str, files: &[&str]) -> LeftBehind {
    let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
    let provider = provider.map_or(ProviderFolder::None, |folder| ProviderFolder::At(PathBuf::from(folder)));
    left_behind("frpc", &provider, Some(Path::new(second_folder)), &files)
}

fn says(text: impl Into<String>, hint: Option<&'static str>) -> LeftBehind {
    LeftBehind {
        text: text.into(),
        hint: hint.map(Hint::new),
    }
}

/// A provider whose folder is not known is not the absence of one, but nothing is promised retried
/// either: the text says why, and names no command.
#[skuld::test]
fn a_provider_whose_folder_is_not_known_is_promised_no_retry() {
    let unknown = |second: Option<&str>, files: &[&str]| {
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        left_behind("frpc", &ProviderFolder::Unknown, second.map(Path::new), &files)
    };

    assert_eq!(
        unknown(Some("/q/Other"), &["/q/Other/b.exe", "/p/a.exe"]),
        says(
            "`frpc` was deleted, but `/q/Other/b.exe`, `/p/a.exe` could not be removed. `/q/Other/b.exe`, \
             `/p/a.exe` are not retried, since the folder this program's shim provider uses is not known: the \
             next install or uninstall of a manager whose provider uses that folder removes them",
            None
        )
    );
    assert_eq!(
        unknown(None, &["/p/a.exe"]),
        says(
            "`frpc` was deleted, but `/p/a.exe` could not be removed. `/p/a.exe` is not retried, since the folder \
             this program's shim provider uses is not known: the next install or uninstall of a manager whose \
             provider uses that folder removes it",
            None
        )
    );

    // No file named.
    assert_eq!(
        unknown(Some("/q/Other"), &[]),
        says(
            format!(
                "{FAILED}. What is in `/q/Other` is not retried, since the folder this program's shim provider uses \
                 is not known: {NEXT} it"
            ),
            None
        )
    );
    assert_eq!(
        unknown(None, &[]),
        says(
            format!("{FAILED}. Nothing is retried, since the folder this program's shim provider uses is not known"),
            None
        )
    );
}

#[skuld::test]
fn a_file_in_the_providers_folder_is_retried_by_running_uninstall_again() {
    assert_eq!(
        left(Some("/p/Goetia"), "/p/Goetia", &["/P/goetia/a.exe"]),
        says(
            "`frpc` was deleted, but `/P/goetia/a.exe` could not be removed",
            Some("Run `goetia daemon uninstall frpc` again to retry `/P/goetia/a.exe`")
        )
    );
}

#[skuld::test]
fn a_file_outside_the_providers_folder_is_not_promised_a_retry() {
    assert_eq!(
        left(Some("/p/Goetia"), "/q/Other", &["/q/Other/b.exe"]),
        says(
            format!(
                "`frpc` was deleted, but `/q/Other/b.exe` could not be removed. `/q/Other/b.exe` is not in the folder \
                 this program's shim provider uses, so another `uninstall` does not retry it: {NEXT} it"
            ),
            None
        )
    );
}

#[skuld::test]
fn files_in_both_get_each_their_own_advice() {
    assert_eq!(
        left(Some("/p/Goetia"), "/q/Other", &["/p/Goetia/a.exe", "/q/Other/b.exe"]),
        says(
            format!(
                "`frpc` was deleted, but `/p/Goetia/a.exe`, `/q/Other/b.exe` could not be removed. `/q/Other/b.exe` is \
                 not in the folder this program's shim provider uses, so another `uninstall` does not retry it: {NEXT} it"
            ),
            Some("Run `goetia daemon uninstall frpc` again to retry `/p/Goetia/a.exe`")
        )
    );
}

#[skuld::test]
fn with_no_provider_nothing_is_retried() {
    assert_eq!(
        left(None, "/q/Other", &["/q/Other/b.exe"]),
        says(
            format!(
                "`frpc` was deleted, but `/q/Other/b.exe` could not be removed. `/q/Other/b.exe` is not retried, since \
                 no shim provider of this program sweeps a folder: {NEXT} it"
            ),
            None
        )
    );
}

#[skuld::test]
fn with_no_provider_and_no_folder_named_nothing_is_retried_and_it_says_so() {
    assert_eq!(
        left_behind("frpc", &ProviderFolder::None, None, &[]),
        says(
            format!("{FAILED}. Nothing is retried, since no shim provider of this program sweeps a folder"),
            None
        )
    );
}

/// The default folder itself, which is what a failed removal of it names, is the provider's.
#[skuld::test]
fn the_providers_folder_itself_is_in_it() {
    assert_eq!(
        left(Some("/p/Goetia"), "/p/Goetia", &["/p/Goetia"])
            .hint
            .as_ref()
            .map(crate::error::Hint::text),
        Some("Run `goetia daemon uninstall frpc` again to retry `/p/Goetia`")
    );
}

#[skuld::test]
fn a_failure_that_names_no_file_says_where_the_files_may_be() {
    assert_eq!(left(Some("/p/Goetia"), "/p/Goetia", &[]), says(FAILED, Some(RETRY_ALL)));
    assert_eq!(
        left(Some("/p/Goetia"), "/q/Other", &[]),
        says(
            format!("{FAILED}. Another `uninstall` does not retry what is in `/q/Other`: {NEXT} it"),
            Some(RETRY_ALL)
        )
    );
    assert_eq!(
        left(None, "/q/Other", &[]),
        says(
            format!(
                "{FAILED}. What is in `/q/Other` is not retried, since no shim provider of this program sweeps a \
                 folder: {NEXT} it"
            ),
            None
        )
    );
}

/// A failure that names no file, for a service whose host folder this uninstall does not sweep:
/// only the provider's folder is the one to retry.
#[skuld::test]
fn a_folder_this_uninstall_does_not_sweep_is_not_named() {
    assert_eq!(
        left_behind("frpc", &ProviderFolder::At(PathBuf::from("/p/Goetia")), None, &[]),
        says(FAILED, Some(RETRY_ALL))
    );
}

fn second(host: &str, provider: Option<&str>, default: &str) -> Option<PathBuf> {
    second_folder(Path::new(host), provider.map(Path::new), || Ok(PathBuf::from(default)))
        .unwrap()
        .map(Path::to_path_buf)
}

#[skuld::test]
fn the_default_folder_is_swept_as_the_second_when_it_is_not_the_providers() {
    let default = "C:/Program Files/Goetia";

    assert_eq!(second(default, Some("D:/Other"), default), Some(PathBuf::from(default)));
    assert_eq!(second(default, None, default), Some(PathBuf::from(default)));
    assert_eq!(
        second("c:/program files/GOETIA", Some("D:/Other"), default),
        Some(PathBuf::from("c:/program files/GOETIA"))
    );
}

#[skuld::test]
fn the_providers_folder_is_never_the_second() {
    let default = "C:/Program Files/Goetia";

    assert_eq!(second(default, Some("c:/program files/goetia"), default), None);
    assert_eq!(second("D:/Other", Some("d:/other"), default), None);
}

/// A consumer's installer may place a file with a stock shim's name in its own folder.
#[skuld::test]
fn a_folder_that_is_neither_the_default_nor_the_providers_is_never_swept() {
    let default = "C:/Program Files/Goetia";

    assert_eq!(second("D:/Installer", Some("E:/Other"), default), None);
    assert_eq!(second("D:/Installer", None, default), None);
    assert_eq!(second("D:/Installer", Some("C:/Program Files/Goetia"), default), None);
}

/// Where the default folder is matters only for a folder that is not the provider's.
#[skuld::test]
fn the_default_folder_is_not_resolved_for_the_providers_folder() {
    let chosen = second_folder(Path::new("D:/Other"), Some(Path::new("D:/Other")), || {
        Err(Error::os("locate %ProgramFiles%", std::io::Error::other("x")))
    });

    assert!(matches!(chosen, Ok(None)));
}

#[skuld::test]
fn an_unresolvable_default_folder_is_an_error_for_any_other_folder() {
    let chosen = second_folder(Path::new("D:/Other"), Some(Path::new("E:/P")), || {
        Err(Error::os("locate %ProgramFiles%", std::io::Error::other("x")))
    });

    assert!(chosen.is_err());
}

#[cfg(windows)]
mod windows {
    use std::fs::{self, File, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    use super::system::{expand_environment, remove_if_empty_default, unexpanded};
    use super::*;
    use crate::backend::scm::shim::acl::acl_tests::windows::junction;
    use crate::backend::scm::shim::acl::{CheckPermissions, FolderCheck};
    use crate::backend::scm::test_support::short;
    use crate::backend::scm::wide::wide_null_cut;
    use crate::error::Error;

    /// No check on the folder.
    fn off() -> FolderCheck {
        FolderCheck::new(CheckPermissions::Disable)
    }

    /// The check a program uses: a folder in the temp directory fails it, since its owner's account
    /// has rights over it.
    fn on() -> FolderCheck {
        FolderCheck::new(CheckPermissions::Enable)
    }

    /// What `--json` reports is the exact text of the reason an enumeration stopped; only the
    /// human report escapes it.
    #[skuld::test]
    fn an_enumeration_that_stopped_keeps_the_exact_text_of_its_reason() {
        let entry = crate::manager::Installed::Undetermined {
            name: None,
            reason: crate::error::Reason::said("stopped\u{1b}[31m"),
        };

        let e = super::system::why_unfinished(entry);

        assert_eq!(
            e.report_unescaped().to_string(),
            "failed to enumerate the services: stopped\u{1b}[31m"
        );
        assert_eq!(
            e.report().to_string(),
            "failed to enumerate the services: stopped\\u{1b}[31m"
        );
    }

    const HEX_C: &str = "cc7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const HEX_F: &str = "ff7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    /// A default folder that no folder under test is.
    fn elsewhere() -> Result<PathBuf> {
        Ok(PathBuf::from(r"Z:\no\such\default"))
    }

    fn shim_in(dir: &Path, hex: &str) -> PathBuf {
        dir.join(format!("goetia-shim-{hex}.exe"))
    }

    #[skuld::test]
    fn normalise_equates_spellings() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let file = shim_in(dir.path(), SHIM_HEX);
        fs::write(&file, b"x").unwrap();
        let link = dir.path().join("link");
        junction(&link, dir.path());
        let name = file.file_name().unwrap();
        let shown = file.to_string_lossy().into_owned();
        let final_path = fs::canonicalize(&file).unwrap();

        let spellings = [
            file.clone(),
            short(&file),
            final_path.clone(),
            dir.path().join("sub").join("..").join(name),
            PathBuf::from(shown.replace('\\', r"\\")),
            PathBuf::from(shown.replace('\\', "/")),
            link.join(name),
            PathBuf::from(shown.to_uppercase()),
        ];

        let wanted = normalise(&file);
        assert!(!wanted.starts_with(r"\\?\"), "{}", wanted.display());
        assert_eq!(wanted.file_name(), Some(name));
        for spelling in &spellings {
            assert_eq!(normalise(spelling), wanted, "{}", spelling.display());
        }
    }

    #[skuld::test]
    fn normalise_of_a_missing_file_is_lexical() {
        assert_eq!(
            normalise(Path::new(r"C:\goetia-sweep-test-missing\a\..\\b\.\c.exe")),
            PathBuf::from(r"C:\goetia-sweep-test-missing\b\c.exe")
        );
    }

    #[skuld::test]
    fn sweep_reports_every_failure() {
        let dir = tempfile::tempdir().unwrap();
        // Held open without delete sharing: deleting each fails with a sharing violation.
        let held: Vec<(PathBuf, File)> = [SHIM_HEX, HEX_B, HEX_C]
            .iter()
            .map(|hex| {
                let path = shim_in(dir.path(), hex);
                fs::write(&path, b"x").unwrap();
                let file = OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .open(&path)
                    .unwrap();
                (path, file)
            })
            .collect();
        // Sorts after the held ones: deleted only if the sweep goes on past their failures.
        let free = shim_in(dir.path(), HEX_F);
        fs::write(&free, b"x").unwrap();
        let other = dir.path().join("notes.txt");
        fs::write(&other, b"x").unwrap();

        let failure = sweep_folder(dir.path(), &[], &off(), elsewhere).expect_err("three files cannot be deleted");

        let held_paths: Vec<PathBuf> = held.iter().map(|(path, _)| path.clone()).collect();
        assert_eq!(
            failure.not_deleted, held_paths,
            "each file it could not delete, in order"
        );
        let report = failure.error.report().to_string();
        let mut at = 0;
        for (path, _) in &held {
            let found = report[at..].find(&path.display().to_string());
            assert!(found.is_some(), "{} in order in: {report}", path.display());
            at += found.unwrap();
        }
        assert!(!free.exists(), "the sweep stopped at the first failure");
        assert!(other.exists(), "a file that is not a shim file is never touched");
        assert!(held.iter().all(|(path, _)| path.exists()));
    }

    #[skuld::test]
    fn sweep_folder_keeps_an_explicit_referenced_file() {
        let dir = tempfile::tempdir().unwrap();
        let (kept, swept) = (shim_in(dir.path(), SHIM_HEX), shim_in(dir.path(), HEX_B));
        fs::write(&kept, b"x").unwrap();
        fs::write(&swept, b"x").unwrap();

        // The reference is spelled another way than the folder: both are normalised.
        sweep_folder(dir.path(), &[normalise(&short(&kept))], &off(), elsewhere).unwrap();

        assert!(kept.exists());
        assert!(!swept.exists());
    }

    /// What a repair sets a folder at the shim's name aside as.
    #[skuld::test]
    fn sweep_removes_a_folder_a_repair_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let aside = dir.path().join(format!("goetia-shim-{SHIM_HEX}.k3j9.stale.exe"));
        fs::create_dir(&aside).unwrap();
        fs::write(aside.join("inside"), b"x").unwrap();

        sweep_folder(dir.path(), &[], &off(), elsewhere).unwrap();

        assert!(!aside.exists());
    }

    /// A folder that cannot be listed is said so once, not by the sweep of its files and again by
    /// the check whether it is empty.
    #[skuld::test]
    fn a_folder_that_cannot_be_listed_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_folder = dir.path().join("file.txt");
        fs::write(&not_a_folder, b"x").unwrap();

        let failure = sweep_folder(&not_a_folder, &[], &off(), elsewhere).expect_err("a file cannot be listed");

        let report = failure.error.report().to_string();
        assert_eq!(report.matches("file.txt").count(), 1, "{report}");
        assert!(failure.not_deleted.is_empty(), "nothing was tried to be deleted");
    }

    /// A folder that is not there has nothing to sweep, and is not checked: the check would judge
    /// its first existing ancestor, which a folder made by someone else meanwhile is not.
    #[skuld::test]
    fn sweep_of_a_folder_that_is_not_there_is_skipped_before_the_check() {
        let dir = tempfile::tempdir().unwrap();

        sweep_folder(&dir.path().join("missing"), &[], &on(), elsewhere)
            .expect("a folder in the temp directory would be refused, if it were checked");
    }

    /// A folder whose metadata cannot be read is not known to be absent: it is a failure of the
    /// sweep, with the path, and nothing is swept or removed.
    #[skuld::test]
    fn a_folder_whose_metadata_cannot_be_read_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        // `?` is not valid in a name: the answer is not "not found".
        let unreadable = dir.path().join("what?");

        let failure = sweep_folder(&unreadable, &[], &off(), elsewhere).expect_err("not known to be absent");

        let report = failure.error.report().to_string();
        assert!(report.contains("what?"), "{report}");
        assert!(failure.not_deleted.is_empty());
    }

    /// A folder the check refuses is not swept, and the refusal is the sweep's failure.
    #[skuld::test]
    fn a_folder_the_check_refuses_is_not_swept() {
        let dir = tempfile::tempdir().unwrap();
        let file = shim_in(dir.path(), SHIM_HEX);
        fs::write(&file, b"x").unwrap();

        let failure = sweep_folder(dir.path(), &[], &on(), elsewhere)
            .expect_err("a folder in the temp directory gives its owner's account rights over it");

        assert!(matches!(*failure.error, Error::FolderUnsafe { .. }), "{failure:?}");
        assert!(file.exists(), "a refused folder is not swept");
    }

    #[skuld::test]
    fn an_empty_folder_is_removed_only_when_it_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Goetia");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("notes.txt"), b"x").unwrap();

        remove_if_empty_default(&folder, || Ok(true)).unwrap();
        assert!(folder.is_dir(), "a folder that holds anything stays");

        fs::remove_file(folder.join("notes.txt")).unwrap();
        remove_if_empty_default(&folder, || Ok(false)).unwrap();
        assert!(folder.is_dir(), "a folder that is not the default stays");

        remove_if_empty_default(&folder, || Ok(true)).unwrap();
        assert!(!folder.exists());
        remove_if_empty_default(&folder, || unreachable!("a folder that is gone is not asked about")).unwrap();
    }

    /// A folder that cannot be listed is not known to be empty: the failure comes back, and the
    /// folder is not asked about. One that is not there has nothing to remove.
    #[skuld::test]
    fn a_folder_that_cannot_be_listed_is_a_failure_of_the_removal() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_folder = dir.path().join("file.txt");
        fs::write(&not_a_folder, b"x").unwrap();

        let failure = remove_if_empty_default(&not_a_folder, || unreachable!("a folder not known to be empty"))
            .expect_err("a file cannot be listed");

        let report = failure.error.report().to_string();
        assert!(report.contains("file.txt"), "{report}");
        assert!(failure.not_deleted.is_empty());
        assert!(not_a_folder.exists());
    }

    /// The default folder the caller resolved is the one the sweep removes by, and the one a
    /// failure to resolve reports: nothing else is asked.
    #[skuld::test]
    fn the_sweep_removes_an_empty_folder_by_the_default_it_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Goetia");
        fs::create_dir(&folder).unwrap();

        sweep_folder(&folder, &[], &off(), elsewhere).unwrap();
        assert!(folder.is_dir(), "a folder that is not the default stays");

        sweep_folder(&folder, &[], &off(), || Ok(folder.clone())).unwrap();
        assert!(!folder.exists());
    }

    #[skuld::test]
    fn the_sweep_reports_a_default_that_could_not_be_resolved_when_the_folder_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let failure = sweep_folder(dir.path(), &[], &off(), || {
            Err(Error::os("locate %ProgramFiles%", std::io::Error::other("no")))
        })
        .expect_err("an empty folder needs the answer");
        assert!(
            failure.error.report().to_string().contains("locate %ProgramFiles%"),
            "{}",
            failure.error.report()
        );
        assert!(dir.path().is_dir());
    }

    /// Where the default folder is matters only for a folder that is empty: a failure to find it is
    /// not reported for one that is not, and does not fail the sweep of the files.
    #[skuld::test]
    fn a_default_folder_that_cannot_be_located_is_reported_only_when_it_matters() {
        let dir = tempfile::tempdir().unwrap();
        let unlocated = || Err(Error::os("locate %ProgramFiles%", std::io::Error::other("no")));
        fs::write(dir.path().join("notes.txt"), b"x").unwrap();

        remove_if_empty_default(dir.path(), unlocated).unwrap();

        fs::remove_file(dir.path().join("notes.txt")).unwrap();
        let failure = remove_if_empty_default(dir.path(), unlocated).expect_err("an empty folder needs the answer");
        assert!(
            failure.error.report().to_string().contains("locate %ProgramFiles%"),
            "{}",
            failure.error.report()
        );
        assert!(failure.not_deleted.is_empty());
        assert!(dir.path().is_dir());
    }

    #[skuld::test]
    fn environment_variables_in_an_image_path_are_expanded() {
        let root = std::env::var("SystemRoot").expect("SystemRoot");

        assert_eq!(expand_environment(r"%SystemRoot%\x.exe"), format!(r"{root}\x.exe"));
        assert_eq!(
            expand_environment(r"%goetia_no_such_variable%\x.exe"),
            r"%goetia_no_such_variable%\x.exe"
        );
        assert_eq!(expand_environment(r"C:\a\b.exe"), r"C:\a\b.exe");
    }

    #[skuld::test]
    fn text_is_expanded_up_to_its_first_nul() {
        let root = std::env::var("SystemRoot").expect("SystemRoot");

        assert_eq!(
            expand_environment("%SystemRoot%\\x.exe\0tail"),
            format!(r"{root}\x.exe")
        );
    }

    #[skuld::test]
    fn text_the_system_could_not_expand_is_kept_up_to_its_first_nul() {
        assert_eq!(unexpanded(&wide_null_cut("C:\\a\\b.exe\0tail")), r"C:\a\b.exe");
        assert_eq!(unexpanded(&wide_null_cut("C:\\a\\b.exe")), r"C:\a\b.exe");
        assert_eq!(unexpanded(&wide_null_cut("\0tail")), "");
    }

    // What the tasks reference ----------------------------------------------------------------------------------------

    mod tasks {
        use std::io;

        use super::super::system::task_hosts;
        use super::super::unreferenced;
        use super::super::*;
        use crate::backend::scm::manager::task::api::Registered;
        use crate::backend::scm::manager::task::fake::Fake;
        use crate::backend::scm::test_support::{registered_task, task_host, task_spec};
        use crate::error::Error;

        fn broken() -> Error {
            Error::os("read the task", io::Error::other("denied"))
        }

        /// A shim file a task runs is referenced, so the sweep keeps it: the task is the only thing
        /// that names it.
        #[skuld::test]
        fn referenced_hosts_names_a_tasks_action_executable() {
            let host = task_host().exe;
            let fake = Fake::new();
            fake.on_names(Ok(vec!["nightly".to_owned()]))
                .on_get(Ok(Some(registered_task(&task_spec(None), false))));

            let hosts = task_hosts(&fake).unwrap();

            assert!(hosts.contains(&normalise(&host)), "{hosts:?}");
            assert!(
                unreferenced(&[normalise(&host)], &hosts).is_empty(),
                "a shim file a task references is not swept"
            );
        }

        /// A task that is not goetia's is read by its XML alone: what it runs is referenced all the same.
        #[skuld::test]
        fn a_tasks_executable_is_named_whether_or_not_the_task_is_goetias() {
            let fake = Fake::new();
            fake.on_names(Ok(vec!["theirs".to_owned()])).on_get(Ok(Some(Registered {
                xml: r"<Task><Actions><Exec><Command>C:\their\tool.exe</Command></Exec></Actions></Task>".to_owned(),
                data: String::new(),
                enabled: Some(true),
            })));

            let hosts = task_hosts(&fake).unwrap();

            assert!(hosts.contains(&normalise(Path::new(r"C:\their\tool.exe"))), "{hosts:?}");
        }

        #[skuld::test]
        fn a_task_that_is_gone_since_it_was_listed_and_a_name_that_is_no_id_reference_nothing() {
            let fake = Fake::new();
            fake.on_names(Ok(vec!["gone".to_owned(), "not an id!".to_owned()]))
                .on_get(Ok(None));

            assert!(task_hosts(&fake).unwrap().is_empty());
        }

        /// A read that failed or did not finish says nothing of what the unread tasks reference, which
        /// must not be taken for nothing.
        #[skuld::test]
        fn a_failed_task_read_fails_the_reference_read() {
            let fake = Fake::new();
            fake.on_names(Err(broken()));
            assert!(task_hosts(&fake).is_err(), "the enumeration failed");

            let fake = Fake::new();
            fake.on_names(Ok(vec!["nightly".to_owned()])).on_get(Err(broken()));
            assert!(task_hosts(&fake).is_err(), "a task could not be read");

            let fake = Fake::new();
            fake.on_names(Ok(vec!["nightly".to_owned()]))
                .on_get(Ok(Some(Registered {
                    xml: "<Task><Actions>".to_owned(),
                    data: String::new(),
                    enabled: Some(true),
                })));
            assert!(task_hosts(&fake).is_err(), "a task's XML could not be read");
        }

        /// Every task is tried: one that fails does not hide the one after it, and both are reported.
        #[skuld::test]
        fn every_failed_task_is_reported() {
            let fake = Fake::new();
            fake.on_names(Ok(vec!["one".to_owned(), "two".to_owned()]))
                .on_get(Err(broken()))
                .on_get(Err(broken()));

            let said = task_hosts(&fake).unwrap_err().report().to_string();

            assert!(said.contains("`one`") && said.contains("`two`"), "{said}");
            fake.finish();
        }
    }
}
