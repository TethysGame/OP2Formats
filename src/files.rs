//! Where the readers find files they are given by path: the disk, or a program's own [`FileSource`] where there is
//! none to read (a browser page, whose files are in memory) or the files are elsewhere (an archive, a test's).
//!
//! Only reading by path goes through it. What the crate writes (a map's `save`, an extracted installer) goes to the
//! disk, and what installs there (`inno::Installer::extract` of one opened by `open`, `opu::install`) also reads
//! there; every writer also gives its bytes or text, and the installers their files (`inno::Installer::unpack`,
//! `opu::unpack`).

use std::cell::Cell;
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

/// What [`FileSource::open`] gives: any reader that can seek (a `File`, a `Cursor` of bytes).
pub trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Folder,
}

/// Files by path, as a disk has them. A path is one the caller of the crate gave, one [`Self::list`] gave, or either
/// joined ([`Path::join`]) with a name the crate looks for (`OPU`, `base`, `drive_c`), which may not be there. On
/// Windows a joined path can mix `/` and `\`: compare paths as [`Path`]s, not as text. A source needs no working
/// folder, links or case-insensitive names (the readers look a name up in the folder's list when it isn't there as
/// spelled).
pub trait FileSource: Send + Sync {
    /// The file at `path`, from its start; `NotFound` if there is none.
    fn open(&self, path: &Path) -> io::Result<Box<dyn ReadSeek>>;
    /// The files and folders directly in the folder `path`, in any order, each as `path` joined with its name, and
    /// which of the two it is.
    fn list(&self, path: &Path) -> io::Result<Vec<(PathBuf, FileKind)>>;
    /// What is at `path`, if anything.
    fn kind(&self, path: &Path) -> Option<FileKind>;
}

static SOURCE: RwLock<Option<&'static dyn FileSource>> = RwLock::new(None);

/// Reads every path from `source` instead of the disk for the rest of the process: call it once at startup, before
/// anything is read (what was already read stays as it is).
pub fn set_file_source(source: &'static dyn FileSource) {
    *SOURCE.write().unwrap_or_else(|e| e.into_inner()) = Some(source);
}

thread_local! {
    /// What this thread reads from instead of [`SOURCE`], inside [`reading_from`] (`Some(None)`: the disk).
    static OVERRIDE: Cell<Option<Option<&'static dyn FileSource>>> = const { Cell::new(None) };
}

/// Runs `f` with this thread's paths read from `source` (`None`: the disk), whatever the process's source is.
#[cfg(any(test, feature = "inno", feature = "opu"))]
pub(crate) fn reading_from<T>(source: Option<&'static dyn FileSource>, f: impl FnOnce() -> T) -> T {
    /// Puts the previous one back, after a panic too.
    struct Restore(Option<Option<&'static dyn FileSource>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OVERRIDE.set(self.0);
        }
    }
    let _restore = Restore(OVERRIDE.replace(Some(source)));
    f()
}

/// Runs `f` with paths read from the disk: the installers write there, so what they look up must be there too. Not
/// for code that calls back into the program (a progress callback), whose own reads would go to the disk as well.
#[cfg(any(test, feature = "inno", feature = "opu"))]
pub(crate) fn on_disk<T>(f: impl FnOnce() -> T) -> T {
    reading_from(None, f)
}

fn source() -> Option<&'static dyn FileSource> {
    if let Some(source) = OVERRIDE.get() {
        return source;
    }
    *SOURCE.read().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn open(path: &Path) -> io::Result<Box<dyn ReadSeek>> {
    match source() {
        None => Ok(Box::new(std::fs::File::open(path)?)),
        Some(s) => s.open(path),
    }
}

pub(crate) fn read(path: &Path) -> io::Result<Vec<u8>> {
    let Some(s) = source() else { return std::fs::read(path) };
    let mut data = Vec::new();
    s.open(path)?.read_to_end(&mut data)?;
    Ok(data)
}

pub(crate) fn read_to_string(path: &Path) -> io::Result<String> {
    String::from_utf8(read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// A folder's entries, in no particular order, each with whether it is a folder. A disk's listing gives the type on
/// most systems (no stat per file: indexing a game folder is part of every mission start); a link is followed.
pub(crate) fn list(dir: &Path) -> io::Result<Vec<(PathBuf, bool)>> {
    if let Some(s) = source() {
        return Ok(s.list(dir)?.into_iter().map(|(p, kind)| (p, kind == FileKind::Folder)).collect());
    }
    let entries = std::fs::read_dir(dir)?.flatten().map(|e| {
        let path = e.path();
        let is_dir = match e.file_type() {
            Ok(t) if !t.is_symlink() => t.is_dir(),
            _ => path.is_dir(),
        };
        (path, is_dir)
    });
    Ok(entries.collect())
}

pub(crate) fn is_file(path: &Path) -> bool {
    source().map_or_else(|| path.is_file(), |s| s.kind(path) == Some(FileKind::File))
}

pub(crate) fn is_dir(path: &Path) -> bool {
    source().map_or_else(|| path.is_dir(), |s| s.kind(path) == Some(FileKind::Folder))
}

pub(crate) fn exists(path: &Path) -> bool {
    source().map_or_else(|| path.exists(), |s| s.kind(path).is_some())
}

/// A source with no files, for the tests of what must not ask it.
#[cfg(test)]
pub(crate) struct NoFiles;

#[cfg(test)]
impl FileSource for NoFiles {
    fn open(&self, _: &Path) -> io::Result<Box<dyn ReadSeek>> {
        Err(io::ErrorKind::NotFound.into())
    }
    fn list(&self, _: &Path) -> io::Result<Vec<(PathBuf, FileKind)>> {
        Err(io::ErrorKind::NotFound.into())
    }
    fn kind(&self, _: &Path) -> Option<FileKind> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_disk_reads_the_disk_and_then_the_source_again() {
        let dir = std::env::temp_dir();
        reading_from(Some(&NoFiles), || {
            assert!(!is_dir(&dir));
            assert!(on_disk(|| is_dir(&dir) && list(&dir).is_ok()));
            assert!(!is_dir(&dir));
            assert!(std::panic::catch_unwind(|| on_disk(|| panic!("in on_disk"))).is_err());
            assert!(!is_dir(&dir), "put back after a panic");
        });
        assert!(is_dir(&dir));
    }
}
