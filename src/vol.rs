//! `.vol` archives: a flat list of named files, stored raw or LZH-compressed (see `lzh`).
//! Layout (all sections are `tag, u32 length`):
//!
//! ```text
//! "VOL " header_len
//!   "volh" 0
//!   "vols" len   u32 names_len, NUL-separated names, padding
//!   "voli" len   14-byte index entries
//! per file: "VBLK" len, data, pad to 4 bytes
//! ```
//!
//! The top bit of each section length is a padding flag, not part of the length.

use std::borrow::Cow;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::Error;
use crate::reader::Reader;

const LENGTH_MASK: u32 = 0x7FFF_FFFF;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Rle,
    Lz,
    Lzh,
    Unknown(u16),
}

impl Compression {
    fn from_code(code: u16) -> Self {
        match code {
            0x100 => Self::None,
            0x101 => Self::Rle,
            0x102 => Self::Lz,
            0x103 => Self::Lzh,
            other => Self::Unknown(other),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VolEntry {
    pub name: String,
    pub compression: Compression,
    /// Size from the index entry (for LZH entries, the stored size, not the decoded one).
    pub size: u32,
    block_offset: usize,
}

pub struct VolArchive {
    storage: Storage,
    entries: Vec<VolEntry>,
}

/// Where the blocks are: in memory, or in the file, read when asked for (the game's archives are ~20 MB together, and
/// a game reads a few files from them once).
enum Storage {
    Memory(Vec<u8>),
    File(PathBuf),
}

impl VolArchive {
    pub fn parse(data: Vec<u8>) -> Result<Self, Error> {
        let entries = Self::parse_index(&data)?;
        Ok(Self { storage: Storage::Memory(data), entries })
    }

    /// Reads only the archive's index from `path`; entries are read from the file when asked for.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let io = |source| Error::Io { path: path.display().to_string(), source };
        let mut f = crate::files::open(path).map_err(io)?;
        let mut head = [0u8; 8];
        f.read_exact(&mut head).map_err(io)?;
        // "VOL " and the length of the header sections (volh, vols, voli) that follow.
        let header_len = (u32::from_le_bytes(head[4..8].try_into().expect("4 bytes")) & LENGTH_MASK) as usize;
        let mut index = head.to_vec();
        f.take(header_len as u64).read_to_end(&mut index).map_err(io)?;
        let entries = Self::parse_index(&index)?;
        Ok(Self { storage: Storage::File(path.to_path_buf()), entries })
    }

    fn parse_index(data: &[u8]) -> Result<Vec<VolEntry>, Error> {
        let mut r = Reader::new(data);
        r.expect_tag(b"VOL ")?;
        r.u32()?;
        r.expect_tag(b"volh")?;
        r.u32()?;

        r.expect_tag(b"vols")?;
        let vols_len = (r.u32()? & LENGTH_MASK) as usize;
        let vols_start = r.pos();
        let names_len = r.u32()? as usize;
        let names: Vec<String> = r
            .bytes(names_len)?
            .split(|&b| b == 0)
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();

        let mut r = Reader::at(data, vols_start + vols_len);
        r.expect_tag(b"voli")?;
        let index_len = (r.u32()? & LENGTH_MASK) as usize;

        let mut entries = Vec::new();
        for name in names.into_iter().take(index_len / 14) {
            let filename_offset = r.u32()?;
            let block_offset = r.u32()? as usize;
            let size = r.u32()?;
            let compression = Compression::from_code(r.u16()?);
            if filename_offset == u32::MAX {
                break;
            }
            entries.push(VolEntry { name, compression, size, block_offset });
        }
        Ok(entries)
    }

    /// The whole archive, when [`Self::parse`] read it from memory.
    pub(crate) fn memory_bytes(&self) -> Option<&[u8]> {
        match &self.storage {
            Storage::Memory(data) => Some(data),
            Storage::File(_) => None,
        }
    }

    pub fn entries(&self) -> &[VolEntry] {
        &self.entries
    }

    /// Raw bytes of an entry. Only uncompressed entries are supported; see `data` for all.
    pub fn read(&self, entry: &VolEntry) -> Result<Cow<'_, [u8]>, Error> {
        if entry.compression != Compression::None {
            return Err(Error::Unsupported(format!(
                "{} is {:?}-compressed; use VolArchive::data to decompress",
                entry.name, entry.compression
            )));
        }
        self.stored(entry)
    }

    /// The entry's bytes as stored in its VBLK block (still compressed if it is).
    pub fn stored(&self, entry: &VolEntry) -> Result<Cow<'_, [u8]>, Error> {
        match &self.storage {
            Storage::Memory(data) => {
                let mut r = Reader::at(data, entry.block_offset);
                r.expect_tag(b"VBLK")?;
                let len = (r.u32()? & LENGTH_MASK) as usize;
                r.bytes(len).map(Cow::Borrowed)
            }
            Storage::File(path) => {
                let io = |source| Error::Io { path: path.display().to_string(), source };
                let mut f = crate::files::open(path).map_err(io)?;
                f.seek(SeekFrom::Start(entry.block_offset as u64)).map_err(io)?;
                let mut head = [0u8; 8];
                f.read_exact(&mut head).map_err(io)?;
                Reader::new(&head).expect_tag(b"VBLK").map_err(|e| match e {
                    Error::BadTag { expected, found, .. } => Error::BadTag { offset: entry.block_offset, expected, found },
                    e => e,
                })?;
                let len = (u32::from_le_bytes(head[4..8].try_into().expect("4 bytes")) & LENGTH_MASK) as usize;
                // Reserve no more than the file still holds: a damaged length must not claim gigabytes up front.
                let left = f.seek(SeekFrom::End(0)).map_err(io)?.saturating_sub(entry.block_offset as u64 + 8);
                f.seek(SeekFrom::Start(entry.block_offset as u64 + 8)).map_err(io)?;
                let mut data = Vec::with_capacity(len.min(usize::try_from(left).unwrap_or(usize::MAX)));
                f.take(len as u64).read_to_end(&mut data).map_err(io)?;
                if data.len() < len {
                    return Err(Error::Truncated { offset: entry.block_offset + 8 + data.len(), wanted: len - data.len() });
                }
                Ok(Cow::Owned(data))
            }
        }
    }

    /// The entry's contents, decompressing LZH entries.
    pub fn data(&self, entry: &VolEntry) -> Result<Cow<'_, [u8]>, Error> {
        match entry.compression {
            Compression::None => self.stored(entry),
            Compression::Lzh => Ok(Cow::Owned(crate::lzh::decompress(&self.stored(entry)?))),
            other => Err(Error::Unsupported(format!("{} uses unsupported compression {other:?}", entry.name))),
        }
    }

    /// Like [`Self::data`], for archives that aren't trusted (a mod's): an entry whose contents come to more than
    /// `max` bytes is refused with [`Error::Invalid`] instead of being unpacked in full. An LZH stream can expand
    /// about fifty-fold, so the cap bounds the memory a small crafted entry can claim, and decoding stops one byte
    /// past `max`, so the work is bounded too. Entries stored uncompressed are held to the same cap (their block is
    /// read before it is checked). An LZH stream's final padding bits can decode a few bytes past the true size, so a
    /// caller that knows the size should allow some slack over it and truncate afterwards.
    pub fn data_limited(&self, entry: &VolEntry, max: usize) -> Result<Cow<'_, [u8]>, Error> {
        let too_big = || Error::Invalid(format!("{} is more than {max} bytes", entry.name));
        match entry.compression {
            Compression::None => {
                let data = self.stored(entry)?;
                if data.len() > max { Err(too_big()) } else { Ok(data) }
            }
            Compression::Lzh => {
                let data = crate::lzh::decompress_limited(&self.stored(entry)?, max.saturating_add(1));
                if data.len() > max { Err(too_big()) } else { Ok(Cow::Owned(data)) }
            }
            other => Err(Error::Unsupported(format!("{} uses unsupported compression {other:?}", entry.name))),
        }
    }

    pub fn find(&self, name: &str) -> Option<&VolEntry> {
        self.entries.iter().find(|e| e.name.eq_ignore_ascii_case(name))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A two-file archive, uncompressed.
    fn sample() -> Vec<u8> {
        build(&[("a.txt", b"hello"), ("B.MAP", b"map!")])
    }

    /// An archive of `files`, uncompressed.
    pub(crate) fn build(files: &[(&str, &[u8])]) -> Vec<u8> {
        let names: Vec<u8> = files.iter().flat_map(|(n, _)| n.bytes().chain([0])).collect();
        let mut vols = (names.len() as u32).to_le_bytes().to_vec();
        vols.extend(&names);
        while !vols.len().is_multiple_of(4) {
            vols.push(0);
        }
        let header_len = 8 + 8 + vols.len() + 8 + 14 * files.len();
        let (mut blocks, mut index, mut name_at) = (Vec::new(), Vec::new(), 0);
        for &(n, data) in files {
            index.extend((name_at as u32).to_le_bytes());
            index.extend(((8 + header_len + blocks.len()) as u32).to_le_bytes());
            index.extend((data.len() as u32).to_le_bytes());
            index.extend(0x100u16.to_le_bytes());
            name_at += n.len() + 1;
            blocks.extend(b"VBLK");
            blocks.extend((data.len() as u32 | 0x8000_0000).to_le_bytes());
            blocks.extend(data);
            while !blocks.len().is_multiple_of(4) {
                blocks.push(0);
            }
        }
        let mut out = b"VOL ".to_vec();
        out.extend((header_len as u32 | 0x8000_0000).to_le_bytes());
        out.extend(b"volh");
        out.extend(0x8000_0000u32.to_le_bytes());
        out.extend(b"vols");
        out.extend((vols.len() as u32 | 0x8000_0000).to_le_bytes());
        out.extend(&vols);
        out.extend(b"voli");
        out.extend(((14 * files.len()) as u32 | 0x8000_0000).to_le_bytes());
        out.extend(&index);
        out.extend(&blocks);
        out
    }

    #[test]
    fn reads_from_memory_and_from_the_file_alike() {
        let bytes = sample();
        let path = std::env::temp_dir().join(format!("op2-formats-vol-{}.vol", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let (mem, file) = (VolArchive::parse(bytes).unwrap(), VolArchive::open(&path).unwrap());
        for vol in [&mem, &file] {
            assert_eq!(vol.entries().iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["a.txt", "B.MAP"]);
            assert_eq!(&*vol.data(vol.find("A.TXT").unwrap()).unwrap(), b"hello");
            assert_eq!(&*vol.data(vol.find("b.map").unwrap()).unwrap(), b"map!");
        }
        let _ = std::fs::remove_file(&path);
    }

    /// An archive of one entry, `stream` marked as LZH-compressed.
    fn lzh_archive(stream: &[u8]) -> Vec<u8> {
        let mut bytes = build(&[("z.bin", stream)]);
        let voli = bytes.windows(4).position(|w| w == b"voli").unwrap();
        // The index entry: name offset, block offset and size (u32 each), then the compression code.
        bytes[voli + 8 + 12..voli + 8 + 14].copy_from_slice(&0x103u16.to_le_bytes());
        bytes
    }

    #[test]
    fn data_limited_reads_within_the_cap_and_refuses_past_it() {
        let stream = crate::lzh::tests::encode(&[b'Z' as u16; 5_000]);
        let vol = VolArchive::parse(lzh_archive(&stream)).unwrap();
        let entry = vol.find("z.bin").unwrap();
        assert_eq!(entry.compression, Compression::Lzh);
        let all = vol.data(entry).unwrap();
        assert_eq!(all[..5_000], [b'Z'; 5_000]);
        assert_eq!(vol.data_limited(entry, all.len()).unwrap(), all);
        assert!(matches!(vol.data_limited(entry, 4_999), Err(Error::Invalid(_))));
        assert!(matches!(vol.data_limited(entry, 0), Err(Error::Invalid(_))));
        assert_eq!(vol.data_limited(entry, usize::MAX).unwrap(), all);
    }

    #[test]
    fn data_limited_holds_stored_entries_to_the_cap() {
        let vol = VolArchive::parse(sample()).unwrap();
        let entry = vol.find("a.txt").unwrap();
        assert_eq!(&*vol.data_limited(entry, 5).unwrap(), b"hello");
        assert!(matches!(vol.data_limited(entry, 4), Err(Error::Invalid(_))));
    }

    #[test]
    fn a_block_length_past_the_file_is_truncated() {
        let mut bytes = sample();
        let at = VolArchive::parse(bytes.clone()).unwrap().find("a.txt").unwrap().block_offset;
        bytes[at + 4..at + 8].copy_from_slice(&LENGTH_MASK.to_le_bytes());
        let path = std::env::temp_dir().join(format!("op2-formats-vol-long-{}.vol", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        for vol in [VolArchive::parse(bytes).unwrap(), VolArchive::open(&path).unwrap()] {
            assert!(matches!(vol.stored(vol.find("a.txt").unwrap()), Err(Error::Truncated { .. })));
        }
        let _ = std::fs::remove_file(&path);
    }
}
