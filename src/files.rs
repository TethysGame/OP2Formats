//! Where the readers find files they are given by path: the disk, or a program's own [`FileSource`] where there is
//! none to read (a browser page, whose files are in memory) or the files are elsewhere (an archive, a test's).
//!
//! Only reading by path goes through it. What the crate writes (a map's `save`, an extracted installer) and the
//! installers it unpacks are always on the disk; every writer also gives its bytes or text.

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

/// Files by path, as a disk has them. Paths come as the caller of the crate gave them, joined with the names
/// [`Self::list`] gave: a source needs no working folder, links or case-insensitive names (the readers look a name up
/// in the folder's list when it isn't there as spelled).
pub trait FileSource: Send + Sync {
    /// The file at `path`, from its start; `NotFound` if there is none.
    fn open(&self, path: &Path) -> io::Result<Box<dyn ReadSeek>>;
    /// The files and folders directly in the folder `path`, in any order, each as `path` joined with its name.
    fn list(&self, path: &Path) -> io::Result<Vec<PathBuf>>;
    /// What is at `path`, if anything.
    fn kind(&self, path: &Path) -> Option<FileKind>;
}

static SOURCE: RwLock<Option<&'static dyn FileSource>> = RwLock::new(None);

/// Reads every path from `source` instead of the disk for the rest of the process: call it once at startup, before
/// anything is read (what was already read stays as it is).
pub fn set_file_source(source: &'static dyn FileSource) {
    *SOURCE.write().unwrap_or_else(|e| e.into_inner()) = Some(source);
}

fn source() -> Option<&'static dyn FileSource> {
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
        return Ok(s.list(dir)?
            .into_iter()
            .map(|p| {
                let is_dir = s.kind(&p) == Some(FileKind::Folder);
                (p, is_dir)
            })
            .collect());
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
