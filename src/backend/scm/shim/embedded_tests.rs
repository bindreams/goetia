//! `shim_file` on every host. The Windows-only tests stop short of `provide`, which
//! `tests/shim_integration/provision.rs` covers; the ones that set an owner (Administrators) need
//! an elevated token.

use super::*;
use crate::backend::scm::test_support::SHIM_HEX;

#[skuld::test]
fn shim_file_matches_only_shim_names() {
    let current = format!("goetia-shim-{SHIM_HEX}.exe");
    let aside = format!("goetia-shim-{SHIM_HEX}.a1B2c3.stale.exe");

    assert!(matches!(shim_file(&current), Some(ShimFile::Current)));
    assert!(matches!(shim_file(&aside), Some(ShimFile::StaleAside)));
    assert!(matches!(shim_file(&current.to_uppercase()), Some(ShimFile::Current)));
    assert!(matches!(shim_file(&aside.to_uppercase()), Some(ShimFile::StaleAside)));
}

#[skuld::test]
fn shim_file_refuses_what_is_not_a_shim_name() {
    for name in [
        "goetia-shim-notes.exe",
        "goetia-shim.exe",
        "goetia.exe",
        &format!("goetia-shim-{}.exe", &SHIM_HEX[..63]),
        &format!("goetia-shim-{SHIM_HEX}0.exe"),
        &format!("goetia-shim-{}g.exe", &SHIM_HEX[..63]),
        &format!("goetia-shim-{SHIM_HEX}.exe.bak"),
        &format!("goetia-shim-{SHIM_HEX}.stale.exe"),
        &format!("goetia-shim-{SHIM_HEX}..stale.exe"),
        &format!("goetia-shim-{SHIM_HEX}.x.stale.dll"),
        &format!("other-goetia-shim-{SHIM_HEX}.exe"),
        &format!("goetia-shim-{}\u{e9}.exe", &SHIM_HEX[..62]),
        "",
    ] {
        assert!(shim_file(name).is_none(), "{name}");
    }
}

#[skuld::test]
fn a_shim_is_known_by_the_last_part_of_a_path() {
    let shim = format!("goetia-shim-{SHIM_HEX}.exe");
    for folder in ["", r"C:\Goetia\", "C:/Goetia/", r"C:/a b\"] {
        assert_eq!(shim_name(&format!("{folder}{shim}")), Some(shim.as_str()), "{folder}");
    }
    for path in ["", r"C:\Goetia\", r"C:\Goetia\goetia.exe", &format!(r"C:\{shim}\x.exe")] {
        assert_eq!(shim_name(path), None, "{path}");
    }
}

#[cfg(windows)]
mod windows {
    use std::cell::RefCell;
    use std::io::{self, Cursor, Read, Write as _};
    use std::path::{Path, PathBuf};

    use super::stock::*;
    use super::*;
    use crate::backend::scm::dir::dir_tests::link_target;
    use crate::backend::scm::shim::acl::{CheckPermissions, Descriptor, FolderCheck, Judged, display_path, read_chain};
    use crate::backend::scm::test_support::make_mount_point;
    use crate::error::{Error, Result};
    use crate::shim::{HostCommand, ShimProvider};
    use crate::testing::groups::{Group, scm_group};

    fn disabled() -> FolderCheck {
        FolderCheck::new(CheckPermissions::Disable)
    }

    #[skuld::test]
    fn file_name_is_the_hash_of_the_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let provider = EmbeddedStockShim::new(Some(b"abc"), Some(dir.path().to_path_buf()));

        assert_eq!(
            provider.preview().unwrap(),
            HostCommand {
                exe: dir.path().join(format!("goetia-shim-{SHIM_HEX}.exe")),
                args: vec![],
            }
        );
    }

    /// The bytes are `'static` and the digest is of them alone, so the first use keeps the image, digest
    /// included, for every later one.
    #[skuld::test]
    fn the_image_of_the_embedded_bytes_is_made_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let provider = EmbeddedStockShim::new(Some(b"abc"), Some(dir.path().to_path_buf()));
        assert!(provider.image.get().is_none(), "nothing is hashed before it is needed");

        provider.preview().unwrap();

        assert_eq!(
            provider.image.get().map(Image::digest),
            Some(Image::new(b"abc").digest())
        );
    }

    #[skuld::test]
    fn another_content_is_another_name() {
        let dir = tempfile::tempdir().unwrap();
        let named = |bytes: &'static [u8]| {
            EmbeddedStockShim::new(Some(bytes), Some(dir.path().to_path_buf()))
                .preview()
                .unwrap()
                .exe
        };

        assert_ne!(named(b"abc"), named(b"abd"));
        assert_eq!(named(b"abc"), named(b"abc"));
    }

    #[skuld::test]
    fn the_stale_names_a_fresh_file_is_written_under_are_the_sweeps_to_match() {
        let image = Image::new(b"abc");

        assert_eq!(image.hex(), SHIM_HEX);
        let name = image.stale_prefix() + "x1y2z3" + STALE_SUFFIX;
        assert!(matches!(shim_file(&name), Some(ShimFile::StaleAside)), "{name}");
    }

    #[skuld::test]
    fn embed_shim_is_none_without_the_feature() {
        assert!(crate::embed_shim!().is_none());
    }

    #[skuld::test]
    fn none_bytes_report_not_embedded() {
        let dir = tempfile::tempdir().unwrap();
        let provider = EmbeddedStockShim::new(None, Some(dir.path().to_path_buf()));

        assert!(matches!(provider.preview(), Err(Error::ShimNotEmbedded)));
        assert!(matches!(provider.provide(&disabled()), Err(Error::ShimNotEmbedded)));
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "nothing may be written"
        );
    }

    #[skuld::test]
    fn provide_refuses_a_relative_dir() {
        let provider = EmbeddedStockShim::new(Some(b"abc"), Some(PathBuf::from(r"shims\here")));

        for result in [provider.preview(), provider.provide(&disabled())] {
            match result {
                Err(Error::ShimPathRelative { path }) => assert_eq!(path, PathBuf::from(r"shims\here")),
                other => panic!("a relative dir must be refused, got {other:?}"),
            }
        }
        assert!(
            !PathBuf::from(r"shims\here").exists(),
            "nothing may be created under the working directory"
        );
    }

    /// `folder_in(None)`, which `SiblingStockShim` uses, is the default folder, and an absolute
    /// folder is kept as given.
    #[skuld::test]
    fn the_stock_folder_is_the_given_one_or_the_default() {
        assert_eq!(
            folder_in(Some(Path::new(r"C:\shims"))).unwrap(),
            PathBuf::from(r"C:\shims")
        );
        assert_eq!(folder_in(None).unwrap(), default_dir().unwrap());
    }

    #[skuld::test]
    fn a_relative_dir_is_no_folder_and_sweeps_nothing() {
        let provider = EmbeddedStockShim::new(Some(b"abc"), Some(PathBuf::from(r"shims\here")));

        match provider.folder() {
            Err(Error::ShimPathRelative { path }) => assert_eq!(path, PathBuf::from(r"shims\here")),
            other => panic!("a relative dir has no folder, got {other:?}"),
        }
        let failure = provider
            .sweep(&[], &disabled())
            .expect_err("a relative dir cannot be swept");
        assert!(
            matches!(&*failure.error, Error::ShimPathRelative { path } if path == Path::new(r"shims\here")),
            "{:?}",
            failure.error
        );
        assert!(failure.not_deleted.is_empty());
        assert!(!Path::new(r"shims\here").exists());
    }

    #[skuld::test]
    fn an_absolute_dir_is_the_folder() {
        let provider = EmbeddedStockShim::new(None, Some(PathBuf::from(r"C:\shims")));

        assert_eq!(provider.folder().unwrap(), Some(PathBuf::from(r"C:\shims")));
    }

    /// The default folder does not depend on the sibling.
    #[cfg(feature = "cli")]
    #[skuld::test]
    fn the_siblings_folder_is_the_default_one_without_the_sibling() {
        let beside = std::env::current_exe().unwrap().with_file_name("goetia-shim.exe");
        assert!(
            !beside.exists(),
            "this test needs a test binary with no stock shim beside it: {}",
            beside.display()
        );

        assert_eq!(SiblingStockShim.folder().unwrap(), Some(default_dir().unwrap()));
    }

    #[cfg(feature = "cli")]
    #[skuld::test]
    fn sibling_missing_names_the_path() {
        let beside = std::env::current_exe().unwrap().with_file_name("goetia-shim.exe");
        assert!(
            !beside.exists(),
            "this test needs a test binary with no stock shim beside it: {}",
            beside.display()
        );

        for result in [SiblingStockShim.preview(), SiblingStockShim.provide(&disabled())] {
            match result {
                Err(Error::SiblingShimMissing { path }) => assert_eq!(path, beside),
                other => panic!("a missing sibling must name its path, got {other:?}"),
            }
        }
    }

    #[skuld::test]
    fn the_default_folder_is_goetia_under_program_files() {
        let dir = default_dir().unwrap();

        assert!(dir.is_absolute(), "{}", dir.display());
        assert_eq!(dir.file_name().unwrap(), "Goetia");
        assert_eq!(
            dir.parent().unwrap().to_str().map(str::to_lowercase),
            std::env::var("ProgramW6432")
                .or_else(|_| std::env::var("ProgramFiles"))
                .ok()
                .map(|p| p.to_lowercase()),
        );
    }

    /// A reader that hands out at most `step` bytes per `read`.
    struct Trickle<R> {
        inner: R,
        step: usize,
    }

    impl<R: Read> Read for Trickle<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.step);
            self.inner.read(&mut buf[..n])
        }
    }

    #[skuld::test]
    fn a_streamed_hash_is_the_hash_of_the_bytes_however_they_arrive() {
        let bytes: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let whole = Image::new(&bytes).digest();

        for step in [1, 7, 65_536, 1 << 20] {
            let streamed = hash_reader(Trickle {
                inner: Cursor::new(&bytes),
                step,
            })
            .unwrap();
            assert_eq!(streamed, whole, "step {step}");
        }
        assert_eq!(hash_reader(Cursor::new(Vec::new())).unwrap(), Image::new(b"").digest());
    }

    /// What `inspect` says of `path`, as the provider asks it, for the image of `b"abc"`.
    ///
    /// A file a test creates plainly has an owner and DACL that are never the stock ones, which
    /// `inspect` judges after it has opened the file. The cases that end before that (not a file, an
    /// open that is refused) are `Bad` for their own cause: without their branch `inspect` is an
    /// error. The cases after it are made from [`stock_file`] and told apart from the plain one.
    fn inspected(path: &Path) -> Result<Existing> {
        let wanted = Descriptor::for_file().unwrap().wanted().unwrap();
        inspect(path, &Image::new(b"abc"), &wanted)
    }

    /// A file at `path` with the stock owner and permissions and `bytes`, which needs an elevated
    /// token to name Administrators as its owner.
    fn stock_file(path: &Path, bytes: &[u8]) {
        let mut file = Descriptor::for_file().unwrap().create_file(path).unwrap();
        file.write_all(bytes).unwrap();
    }

    #[skuld::test]
    fn a_file_with_the_stock_owner_permissions_and_bytes_is_good(#[fixture(scm_group)] _group: &Group) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shim.exe");
        stock_file(&path, b"abc");

        assert!(matches!(inspected(&path), Ok(Existing::Good)));
    }

    /// The file is stock but for its bytes, so only the hash can make it `Bad`.
    #[skuld::test]
    fn a_stock_file_with_other_bytes_is_bad(#[fixture(scm_group)] _group: &Group) {
        let dir = tempfile::tempdir().unwrap();
        let (same, other) = (dir.path().join("same.exe"), dir.path().join("other.exe"));
        stock_file(&same, b"abc");
        stock_file(&other, b"abd");

        assert!(matches!(inspected(&same), Ok(Existing::Good)));
        assert!(matches!(inspected(&other), Ok(Existing::Bad)));
    }

    /// The bytes are right, so only the owner or the permissions can make it `Bad`: the same bytes
    /// in a stock file are `Good`.
    #[skuld::test]
    fn a_file_with_the_right_bytes_and_other_permissions_is_bad(#[fixture(scm_group)] _group: &Group) {
        let dir = tempfile::tempdir().unwrap();
        let (stock, plain) = (dir.path().join("stock.exe"), dir.path().join("plain.exe"));
        stock_file(&stock, b"abc");
        std::fs::write(&plain, b"abc").unwrap();

        assert!(matches!(inspected(&stock), Ok(Existing::Good)));
        assert!(matches!(inspected(&plain), Ok(Existing::Bad)));
    }

    #[skuld::test]
    fn nothing_at_the_name_is_absent() {
        let dir = tempfile::tempdir().unwrap();

        assert!(matches!(inspected(&dir.path().join("none.exe")), Ok(Existing::Absent)));
    }

    #[skuld::test]
    fn a_directory_at_the_name_is_bad() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shim.exe");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), b"x").unwrap();

        assert!(matches!(inspected(&path), Ok(Existing::Bad)));
    }

    #[skuld::test]
    fn a_file_that_denies_reading_is_bad_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shim.exe");
        std::fs::write(&path, b"abc").unwrap();
        // Everyone is denied reading the data, the owner included: `File::open` is refused.
        let denied = std::process::Command::new("icacls")
            .arg(&path)
            .args(["/deny", "*S-1-1-0:(RD)"])
            .output()
            .unwrap();
        assert!(denied.status.success(), "{}", String::from_utf8_lossy(&denied.stdout));
        assert!(std::fs::File::open(&path).is_err(), "the denial must refuse an open");

        assert!(matches!(inspected(&path), Ok(Existing::Bad)));
    }

    #[skuld::test]
    fn a_file_held_without_sharing_is_bad_not_an_error() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shim.exe");
        std::fs::write(&path, b"abc").unwrap();
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();

        assert!(matches!(inspected(&path), Ok(Existing::Bad)));
    }

    /// The first missing folder of the shim's folder is made in the folder the judgement judged: a parent that became
    /// a mount point after it is refused as not the folder judged, naming the final path judged, and nothing is made
    /// where it leads.
    #[skuld::test]
    fn provide_makes_no_folder_in_a_parent_that_became_a_mount_point_after_the_judgement() {
        let target = link_target();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        let judged_at = RefCell::new(None);
        let judge = |path: &Path| -> Result<Judged> {
            let at = read_chain(path)?.1;
            let mut first = judged_at.borrow_mut();
            if first.is_none() {
                *first = Some(at.clone());
                make_mount_point(&parent, target.path());
            }
            Ok(Judged::At(at))
        };

        let refused = provide_in(&parent.join("shims"), &Image::new(b"abc"), &judge).unwrap_err();

        let judged = display_path(&judged_at.take().expect("the parent was judged"));
        assert!(
            matches!(&refused, Error::FolderNotAsJudged { path, judged: named } if *path == parent && *named == judged),
            "{refused:?}"
        );
        assert_eq!(
            std::fs::read_dir(target.path()).unwrap().count(),
            1,
            "nothing was made where the mount point leads"
        );
    }

    /// The control of the test above: a parent that is as judged gets the shim's folder, and the shim in it. Naming
    /// Administrators as the folder's owner needs an elevated token.
    #[skuld::test]
    fn provide_makes_the_folder_in_a_parent_that_is_as_judged(#[fixture(scm_group)] _group: &Group) {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        let judge = |path: &Path| -> Result<Judged> { Ok(Judged::At(read_chain(path)?.1)) };

        let command = provide_in(&parent.join("shims"), &Image::new(b"abc"), &judge).unwrap();

        assert_eq!(command.exe.parent(), Some(parent.join("shims").as_path()));
        assert!(command.exe.is_file(), "{}", command.exe.display());
    }
}
