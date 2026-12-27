//! The readers on a program's own files (`files::set_file_source`), in a test program of its own: the source is the
//! whole process's.

use std::collections::BTreeMap;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use op2_formats::files::{FileKind, FileSource, ReadSeek, set_file_source};
use op2_formats::placement::Placement;
use op2_formats::{GameFiles, Source, VolArchive, find_in_dir, install};

/// Files in memory by path; a folder is there when a file is below it.
struct Memory(BTreeMap<PathBuf, Vec<u8>>);

impl FileSource for Memory {
    fn open(&self, path: &Path) -> io::Result<Box<dyn ReadSeek>> {
        let data = self.0.get(path).ok_or(io::ErrorKind::NotFound)?;
        Ok(Box::new(Cursor::new(data.clone())))
    }
    fn list(&self, path: &Path) -> io::Result<Vec<(PathBuf, FileKind)>> {
        let below = self.0.keys().filter_map(|p| {
            let mut names = p.strip_prefix(path).ok()?.components();
            let entry = path.join(names.next()?);
            Some((entry, if names.next().is_some() { FileKind::Folder } else { FileKind::File }))
        });
        let mut found: Vec<_> = below.collect();
        found.dedup();
        if found.is_empty() { Err(io::ErrorKind::NotFound.into()) } else { Ok(found) }
    }
    fn kind(&self, path: &Path) -> Option<FileKind> {
        if self.0.contains_key(path) {
            return Some(FileKind::File);
        }
        self.0.keys().any(|p| p.starts_with(path)).then_some(FileKind::Folder)
    }
}

/// An archive holding `name`, stored uncompressed.
fn vol(name: &str, data: &[u8]) -> Vec<u8> {
    let tag = |t: &[u8; 4], len: usize| [&t[..], &(len as u32).to_le_bytes()].concat();
    let mut names = [name.as_bytes(), &[0]].concat();
    let names_len = names.len() as u32;
    names.resize(names.len().next_multiple_of(4), 0);
    let header = 8 + 8 + 4 + names.len() + 8 + 16;
    let mut out = tag(b"VOL ", header);
    out.extend(tag(b"volh", 0));
    out.extend(tag(b"vols", 4 + names.len()));
    out.extend(names_len.to_le_bytes());
    out.extend(names);
    out.extend(tag(b"voli", 14));
    out.extend(0u32.to_le_bytes());
    out.extend((header as u32 + 8).to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(0x100u16.to_le_bytes());
    out.extend([0; 2]);
    out.extend(tag(b"VBLK", data.len()));
    out.extend(data);
    out
}

#[test]
fn an_install_is_read_from_the_source() {
    let game = Path::new("/no such folder/Outpost 2");
    let files = [
        ("Outpost2.exe", b"MZ".to_vec()),
        ("maps.vol", vol("a.map", b"archived")),
        ("both.txt", b"game".to_vec()),
        ("opu/Base/both.txt", b"base".to_vec()),
        ("opu/Base/ui/deep.txt", b"deep".to_vec()),
        ("opu/OPUPatch.dll", b"MZ".to_vec()),
        ("opu/CHANGES.md", b"Update 1.4.1".to_vec()),
        ("colony.placement.lua", b"return {}\n".to_vec()),
    ];
    static MEMORY: OnceLock<Memory> = OnceLock::new();
    let memory = MEMORY.get_or_init(|| Memory(files.map(|(name, data)| (game.join(name), data)).into()));
    assert!(GameFiles::open(game).unwrap().read("both.txt").is_err(), "nothing is on the disk");
    set_file_source(memory);

    // Layered as on a disk: OPU's folders in any case, over the game folder, over its archives.
    let found = GameFiles::open(game).unwrap();
    assert_eq!(found.read("BOTH.TXT").unwrap().0, b"base");
    assert_eq!(found.read("deep.txt").unwrap().0, b"deep");
    let (data, from) = found.read("A.map").unwrap();
    assert_eq!(data, b"archived");
    assert!(matches!(from, Source::Vol { .. }));
    // A path is read as it is.
    assert_eq!(found.read(game.join("both.txt").to_str().unwrap()).unwrap().0, b"game");

    let opu = install::opu_dir(game).unwrap();
    assert_eq!(opu, game.join("opu"));
    assert_eq!(install::opu_version_of(&opu).as_deref(), Some("1.4.1"));
    assert_eq!(find_in_dir(&opu, "opupatch.DLL").unwrap(), opu.join("OPUPatch.dll"));
    assert!(install::check(game).missing.contains(&"sheets.vol"));
    assert!(Placement::read(game.join("colony.placement.lua")).is_ok());

    let missing = VolArchive::open(&game.join("none.vol")).err().unwrap();
    assert!(missing.to_string().contains("none.vol"), "{missing}");
    assert!(find_in_dir(&game.join("none"), "a").is_err());
}
