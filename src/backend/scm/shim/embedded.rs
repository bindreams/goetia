//! The providers that place goetia's own stock shim: `EmbeddedStockShim` from bytes the program
//! carries, and the crate-private `SiblingStockShim` from `goetia-shim.exe` beside the running
//! executable.
//!
//! The shim is a file named for the SHA-256 of its bytes, `goetia-shim-<hex>.exe`, in a folder only
//! Administrators can write to. Several goetia versions can share the folder, each with its own
//! file. `provide` creates the file with the permissions of `Descriptor`, written under a
//! temporary name and then renamed into place, or verifies the file already there (owner,
//! permissions, bytes against its name) and, when any is wrong, renames it aside and writes a fresh
//! one. Both temporary and aside names are `goetia-shim-<hex>.<random>.stale.exe`, so that what a
//! crash leaves is what a sweep finds.
//!
//! [`shim_file`] builds on every host; the providers are Windows-only.
#![cfg_attr(not(windows), allow(dead_code))]

/// What a file name in a shim folder says about the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShimFile {
    /// `goetia-shim-<hex>.exe`: a shim in place.
    Current,
    /// `goetia-shim-<hex>.<random>.stale.exe`: a shim renamed aside by a repair, or half written.
    StaleAside,
}

/// Which kind of shim file `name` is, matched without regard to case, or `None` for any other name:
/// the hash is exactly 64 hexadecimal digits and the random part is not empty.
pub(crate) fn shim_file(name: &str) -> Option<ShimFile> {
    let lower = name.to_ascii_lowercase();
    let rest = lower.strip_prefix("goetia-shim-")?;
    let (hex, rest) = rest.split_at_checked(64)?;
    if !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    if rest == ".exe" {
        return Some(ShimFile::Current);
    }
    let random = rest.strip_prefix('.')?.strip_suffix(".stale.exe")?;
    (!random.is_empty()).then_some(ShimFile::StaleAside)
}

/// The file name in the Windows path `path`, if it is a shim file's (see [`shim_file`]).
pub(crate) fn shim_name(path: &str) -> Option<&str> {
    path.rsplit(['\\', '/']).next().filter(|name| shim_file(name).is_some())
}

#[cfg(windows)]
pub use stock::EmbeddedStockShim;
#[cfg(all(windows, feature = "cli"))]
pub(crate) use stock::SiblingStockShim;
#[cfg(windows)]
pub(in crate::backend::scm) use stock::folder_in;

#[cfg(windows)]
mod stock {
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Write as _};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    use sha2::{Digest as _, Sha256};
    use tempfile::Builder;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::UI::Shell::FOLDERID_ProgramFiles;

    use super::super::acl::{
        Descriptor, FolderCheck, Judged, ObjectSecurity, is_as_wanted, is_unreadable, missing_components, read_object,
        require_acls_under,
    };
    use super::super::marker::read_retrying;
    use super::super::provider::{ShimProvider, require_absolute};
    use super::super::sweep::{SweepFailure, sweep_folder};
    use crate::backend::scm::folder::known_folder;
    use crate::backend::scm::instance::hex_of;
    use crate::error::{Error, Result};
    use crate::shim::HostCommand;

    /// The end of every name a half-written or replaced shim carries; `goetia-shim-<hex>.` begins it.
    pub(super) const STALE_SUFFIX: &str = ".stale.exe";

    /// The folder under `%ProgramFiles%` that [`EmbeddedStockShim`] and `SiblingStockShim` use by default.
    const DEFAULT_FOLDER: &str = "Goetia";

    /// The stock shim from bytes the program carries: `goetia::embed_shim!()` in a program built with
    /// the stock shim, `None` in one built without.
    pub struct EmbeddedStockShim {
        bytes: Option<&'static [u8]>,
        /// `bytes` with their SHA-256, made by the first use: the bytes are `'static`, and every
        /// `preview` and `provide` of one install needs the digest.
        pub(super) image: OnceLock<Image<'static>>,
        dir: Option<PathBuf>,
    }

    impl EmbeddedStockShim {
        /// `dir` is where the file goes (an absolute path; a relative one is refused when used), or
        /// `None` for `%ProgramFiles%\Goetia`, which is looked up only when a `protocol: plain`
        /// install or its preview needs it.
        pub fn new(bytes: Option<&'static [u8]>, dir: Option<PathBuf>) -> Self {
            Self {
                bytes,
                image: OnceLock::new(),
                dir,
            }
        }

        fn image(&self) -> Result<&Image<'static>> {
            let bytes = self.bytes.ok_or(Error::ShimNotEmbedded)?;
            Ok(self.image.get_or_init(|| Image::new(bytes)))
        }

        fn dir(&self) -> Result<PathBuf> {
            folder_in(self.dir.as_deref())
        }
    }

    impl ShimProvider for EmbeddedStockShim {
        /// `<dir>\goetia-shim-<sha256 of the bytes>.exe`, with no arguments. Without bytes it is
        /// [`Error::ShimNotEmbedded`]; with a relative `dir`, [`Error::ShimPathRelative`].
        fn preview(&self) -> Result<HostCommand> {
            let image = self.image()?;
            Ok(preview_in(&self.dir()?, image))
        }

        /// Checks `dir` with `folders`, creates what is missing of it, and leaves the file in place
        /// and verified; see the module documentation. A volume that keeps no ACLs is refused
        /// whatever `folders` says, since there the file's owner and permissions cannot be set or
        /// verified. Runs under the install lock, as every `provide` does: two calls at once can
        /// each set the other's fresh file aside.
        fn provide(&self, folders: &FolderCheck) -> Result<HostCommand> {
            let image = self.image()?;
            provide_in(&self.dir()?, image, &|path| folders.judge(path))
        }

        /// `dir`, or the default folder. With a relative `dir` it is [`Error::ShimPathRelative`].
        fn folder(&self) -> Result<Option<PathBuf>> {
            self.dir().map(Some)
        }

        /// Deletes the shim files in `folder()`, and what a repair or a crash left beside them, that
        /// no path of `referenced` names, and removes it when that leaves it empty and it is the
        /// default folder; see `sweep_folder`, which also refuses a folder `folders` refuses.
        fn sweep(&self, referenced: &[PathBuf], folders: &FolderCheck) -> std::result::Result<(), SweepFailure> {
            let dir = self.dir()?;
            match &self.dir {
                Some(_) => sweep_folder(&dir, referenced, folders, || folder_in(None)),
                // The folder is the default one: the lookup that found it is the answer to the
                // question of where the default folder is.
                None => sweep_folder(&dir, referenced, folders, || Ok(dir.clone())),
            }
        }
    }

    /// The stock shim from `goetia-shim.exe` beside the running executable, into the default folder.
    /// The file is read and hashed on every call, since it can change between two. Only the CLI
    /// provides it.
    #[cfg(feature = "cli")]
    pub(crate) struct SiblingStockShim;

    #[cfg(feature = "cli")]
    impl SiblingStockShim {
        /// The sibling's bytes, or [`Error::SiblingShimMissing`] naming where it should be.
        fn read(&self) -> Result<Vec<u8>> {
            let exe = std::env::current_exe().map_err(|e| Error::os("locate the running executable", e))?;
            let sibling = exe.with_file_name("goetia-shim.exe");
            fs::read(&sibling).map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => Error::SiblingShimMissing { path: sibling },
                _ => Error::os_at("read", sibling, e),
            })
        }
    }

    #[cfg(feature = "cli")]
    impl ShimProvider for SiblingStockShim {
        fn preview(&self) -> Result<HostCommand> {
            let bytes = self.read()?;
            Ok(preview_in(&folder_in(None)?, &Image::new(&bytes)))
        }

        fn provide(&self, folders: &FolderCheck) -> Result<HostCommand> {
            let bytes = self.read()?;
            provide_in(&folder_in(None)?, &Image::new(&bytes), &|path| folders.judge(path))
        }

        /// The default folder, which does not depend on the sibling.
        fn folder(&self) -> Result<Option<PathBuf>> {
            folder_in(None).map(Some)
        }

        /// As [`EmbeddedStockShim`]'s, over the default folder, and whether or not the sibling is there.
        fn sweep(&self, referenced: &[PathBuf], folders: &FolderCheck) -> std::result::Result<(), SweepFailure> {
            let dir = folder_in(None)?;
            sweep_folder(&dir, referenced, folders, || Ok(dir.clone()))
        }
    }

    // The stock shim's bytes ==========================================================================================

    /// The stock shim's bytes and their SHA-256, which is the file's name and what it must hold.
    pub(super) struct Image<'a> {
        bytes: &'a [u8],
        digest: [u8; 32],
    }

    impl<'a> Image<'a> {
        pub(super) fn new(bytes: &'a [u8]) -> Self {
            Self {
                bytes,
                digest: Sha256::digest(bytes).into(),
            }
        }

        pub(super) fn digest(&self) -> [u8; 32] {
            self.digest
        }

        /// The digest as 64 lowercase hexadecimal digits.
        pub(super) fn hex(&self) -> String {
            hex_of(&self.digest)
        }

        fn file_name(&self) -> String {
            format!("goetia-shim-{}.exe", self.hex())
        }

        /// What every temporary and aside name of this shim begins with.
        pub(super) fn stale_prefix(&self) -> String {
            format!("goetia-shim-{}.", self.hex())
        }
    }

    /// The SHA-256 of what `reader` yields, over one pass through a fixed buffer.
    pub(super) fn hash_reader(mut reader: impl Read) -> io::Result<[u8; 32]> {
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match read_retrying(&mut reader, &mut buf)? {
                0 => return Ok(hasher.finalize().into()),
                n => hasher.update(&buf[..n]),
            }
        }
    }

    // Where it goes ===================================================================================================

    /// `%ProgramFiles%\Goetia`.
    pub(super) fn default_dir() -> Result<PathBuf> {
        known_folder(&FOLDERID_ProgramFiles, "%ProgramFiles%").map(|program_files| program_files.join(DEFAULT_FOLDER))
    }

    /// The folder a stock shim goes in: `dir`, or the default one. A relative one is
    /// [`Error::ShimPathRelative`].
    pub(in crate::backend::scm) fn folder_in(dir: Option<&Path>) -> Result<PathBuf> {
        let folder = match dir {
            Some(dir) => dir.to_path_buf(),
            None => default_dir()?,
        };
        require_absolute(&folder)?;
        Ok(folder)
    }

    /// The command for `image` in `dir`, which comes from [`folder_in`].
    fn preview_in(dir: &Path, image: &Image<'_>) -> HostCommand {
        debug_assert!(dir.is_absolute(), "{}", dir.display());
        HostCommand {
            exe: dir.join(image.file_name()),
            args: vec![],
        }
    }

    // Provisioning ====================================================================================================

    /// The core of every `provide`: the file for `image` in `dir`, checked, written or repaired. `judge` is the
    /// provider's [`FolderCheck::judge`].
    pub(super) fn provide_in(
        dir: &Path,
        image: &Image<'_>,
        judge: &impl Fn(&Path) -> Result<Judged>,
    ) -> Result<HostCommand> {
        let command = preview_in(dir, image);
        // Before anything is created, so that a folder under an unsafe ancestor is refused without
        // a trace. For a folder that does not exist this judges its first existing ancestor alone.
        let judged = judge(dir)?;
        require_acls_under(dir)?;
        create_missing(dir, &judged)?;
        // After: the folder itself, which a non-administrator could have made just before this
        // process did (`create_missing` refuses that) or been left with its ancestor's permissions.
        // Nothing reads, writes, renames or deletes in `dir` before this.
        judge(dir)?;
        let file = Descriptor::for_file()?;
        match inspect(&command.exe, image, &file.wanted()?)? {
            Existing::Good => {}
            Existing::Absent => write_fresh(dir, &command.exe, image, &file)?,
            Existing::Bad => {
                rename_aside(dir, &command.exe, image)?;
                write_fresh(dir, &command.exe, image, &file)?;
            }
        }
        Ok(command)
    }

    /// Creates the folders of `dir` that do not exist, outermost first, with the permissions of a
    /// shim folder, the first in the folder `judged` says the check judged.
    fn create_missing(dir: &Path, judged: &Judged) -> Result<()> {
        let missing = missing_components(dir)?;
        if missing.is_empty() {
            return Ok(());
        }
        Descriptor::for_folder()?.create_each(&missing, judged)
    }

    /// What `inspect` found at the file's path.
    pub(super) enum Existing {
        Absent,
        /// A regular file with the wanted owner and permissions and the bytes its name says.
        Good,
        /// Anything else: another kind of object, or a file that cannot be opened or whose
        /// permissions cannot be read as goetia reads them.
        Bad,
    }

    /// Whether the file at `path` is the shim. Only an answer from the system that says nothing
    /// about the file is an error; a file that refuses to be opened or read is not the shim, and a
    /// repair sets it aside.
    pub(super) fn inspect(path: &Path, image: &Image<'_>, wanted: &ObjectSecurity) -> Result<Existing> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Existing::Absent),
            Err(e) => return Err(Error::os_at("read the type of", path, e)),
        };
        if !metadata.file_type().is_file() {
            return Ok(Existing::Bad);
        }
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if refuses_to_open(&e) => return Ok(Existing::Bad),
            Err(e) => return Err(Error::os_at("open", path, e)),
        };
        let actual = match read_object(&file, path.to_path_buf()) {
            Ok(actual) => actual,
            Err(e) if is_unreadable(&e) => return Ok(Existing::Bad),
            Err(e) => return Err(e),
        };
        if !is_as_wanted(&actual, wanted) {
            return Ok(Existing::Bad);
        }
        let found = hash_reader(&file).map_err(|e| Error::os_at("read", path, e))?;
        Ok(if found == image.digest() {
            Existing::Good
        } else {
            Existing::Bad
        })
    }

    /// Whether `error` from opening a file that exists is the file's doing: its permissions refuse
    /// reading, or another process holds it without sharing.
    fn refuses_to_open(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::PermissionDenied || error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
    }

    /// Renames `path` to a name no other file has, which `shim_file` calls
    /// [`StaleAside`](super::ShimFile::StaleAside). The name is reserved by creating a file under it,
    /// which the rename then replaces, so no existing file is.
    fn rename_aside(dir: &Path, path: &Path, image: &Image<'_>) -> Result<()> {
        let prefix = image.stale_prefix();
        let reserved = Builder::new()
            .prefix(&prefix)
            .suffix(STALE_SUFFIX)
            .make_in(dir, |reserved| {
                OpenOptions::new().write(true).create_new(true).open(reserved)
            })
            .map_err(|e| Error::os_at("create a file in", dir, e))?
            .into_temp_path();
        fs::rename(path, &reserved).map_err(|e| Error::os_at("rename aside", path, e))?;
        // The reserved name is the file's now: it stays.
        reserved.keep().map(|_| ()).map_err(|e| {
            let path = e.path.to_path_buf();
            Error::os_at("keep", path, e.error)
        })
    }

    /// Writes `image` to `path`, which does not exist, as a file of `wanted`'s permissions: under a
    /// temporary name in `dir`, then renamed into place, so that `path` never holds half a file. A
    /// file that appeared at `path` meanwhile is not replaced.
    fn write_fresh(dir: &Path, path: &Path, image: &Image<'_>, wanted: &Descriptor) -> Result<()> {
        let prefix = image.stale_prefix();
        let (mut file, temporary) = Builder::new()
            .prefix(&prefix)
            .suffix(STALE_SUFFIX)
            .make_in(dir, |temporary| wanted.create_file(temporary))
            .map_err(|e| Error::os_at("create a file in", dir, e))?
            .into_parts();
        let written = file.write_all(image.bytes).and_then(|()| file.flush());
        // Closed before the file is renamed into place, or deleted for a failed write: the handle
        // allows neither.
        drop(file);
        written.map_err(|e| Error::os_at("write", &temporary, e))?;
        temporary
            .persist_noclobber(path)
            .map_err(|e| Error::os_at("place", path, e.error))
    }
}

#[cfg(test)]
#[path = "embedded_tests.rs"]
mod embedded_tests;
