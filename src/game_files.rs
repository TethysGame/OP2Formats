//! Finds game files by name the way an OPU install layers them: loose files under `OPU/base`
//! override `OPU/maps`, which override the game folder, which overrides `.vol` archives. The OPU folder is the game
//! folder's own, or the one op2-rs installed in its data folder ([`crate::install::opu_dir`]).
//! Lookups are case-insensitive, matching Windows. [`GameFiles::from_memory`] layers files held in memory the same way.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{Error, VolArchive};

/// Where a resolved file came from.
#[derive(Debug, Clone)]
pub enum Source {
    Loose(PathBuf),
    Vol { archive: String, name: String },
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Loose(path) => write!(f, "{}", path.display()),
            Source::Vol { archive, name } => write!(f, "{archive}:{name}"),
        }
    }
}

pub struct GameFiles {
    root: PathBuf,
    /// The folders indexed for loose files, in priority order.
    dirs: Vec<PathBuf>,
    /// Lowercase file name -> first loose file found, in priority order: its folder in `dirs` and its path there
    /// (relative, so the index doesn't hold the folder's path once per file).
    loose: HashMap<String, (usize, PathBuf)>,
    vols: Vec<(String, VolArchive)>,
    /// The files, for files from memory ([`Self::from_memory`]); `None` for a folder on disk.
    memory: Option<Memory>,
}

/// The files of a [`GameFiles`] built from memory.
struct Memory {
    /// The loose files that win their lookups, by their path in [`GameFiles::loose_path`]'s form. A `.vol` in the game
    /// folder is read from its archive's bytes, not kept here a second time.
    files: HashMap<PathBuf, Vec<u8>>,
    /// [`GameFiles::cache_key`]: this instance's own.
    key: PathBuf,
}

impl GameFiles {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, Error> {
        let root = root.into();
        let mut dirs = Vec::new();
        if let Some(opu) = crate::install::opu_dir(&root) {
            // Any case: an install copied from Windows may have `BASE` or `Maps` on a case-sensitive filesystem.
            dirs.extend(["base", "maps"].into_iter().filter_map(|dir| crate::install::resolve_ci(&opu, Path::new(dir))));
        }
        let mut loose = HashMap::new();
        for (k, d) in dirs.iter().enumerate() {
            index_dir(d, d, k, true, &mut loose);
        }
        dirs.push(root.clone());
        index_dir(&root, &root, dirs.len() - 1, false, &mut loose);

        let mut vols = Vec::new();
        let vol_paths: Vec<_> = read_dir_sorted(&root)
            .into_iter()
            .map(|(p, _)| p)
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("vol")))
            .collect();
        for path in vol_paths {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            vols.push((name, VolArchive::open(&path)?));
        }

        Ok(Self { root, dirs, loose, vols, memory: None })
    }

    /// A game folder's files held in memory (a browser page given the files the player picked), each by its path
    /// relative to the game folder (`/` or `\\` separated). The caller strips the picked folder's own name from the
    /// paths: `Outpost2.exe` must be at the top, else this is an error. `.` components are dropped, a `..` is an error,
    /// and entries whose path ends in a separator (folders) are skipped.
    ///
    /// Lookups follow [`Self::open`]: by file name in any case, a loose file in OPU's `base` over one in its `maps`
    /// over one in the game folder, then the game folder's `.vol` archives in path order; within a layer, the first
    /// path in sorted order. The `OPU`, `base` and `maps` folders are found in any case, the exact spelling first;
    /// between two other spellings this takes the first in sorted order, where a folder on disk takes the first its
    /// listing gives. Only the OPU folder among the files counts (not op2-rs's own). Files no lookup reaches are
    /// dropped, and so are loose files that another of the same name overrides; a later copy of the same path
    /// replaces an earlier one.
    ///
    /// [`Self::root`] is empty, and the paths [`Self::loose_path`] and [`Self::loose_files`] give are relative to the
    /// game folder, with no file on disk behind them: [`Self::read`] and [`Self::read_loose`] read them.
    pub fn from_memory(files: impl IntoIterator<Item = (String, Vec<u8>)>) -> Result<Self, Error> {
        // Sorted by path components, as `open`'s sorted, depth-first listing visits them.
        let mut sorted: BTreeMap<Vec<String>, Vec<u8>> = BTreeMap::new();
        for (path, data) in files {
            if path.ends_with(['/', '\\']) {
                continue;
            }
            let parts = memory_path(&path)?;
            if !parts.is_empty() {
                sorted.insert(parts, data);
            }
        }
        if !sorted.keys().any(|p| p.len() == 1 && p[0].eq_ignore_ascii_case("Outpost2.exe")) {
            return Err(Error::Invalid(
                "no Outpost2.exe at the top of the files: their paths are relative to the game folder, without the \
                 folder's own name"
                    .into(),
            ));
        }
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut prefixes: Vec<Vec<String>> = Vec::new();
        if let Some(opu) = folder_ci(sorted.keys(), &[], "OPU") {
            for dir in ["base", "maps"] {
                if let Some(d) = folder_ci(sorted.keys(), std::slice::from_ref(&opu), dir) {
                    dirs.push([&opu, &d].iter().collect());
                    prefixes.push(vec![opu.clone(), d]);
                }
            }
        }
        dirs.push(PathBuf::new());
        let mut loose = HashMap::new();
        // Lowercase file name -> the winning loose file's bytes (none for a `.vol` in the game folder).
        let mut contents: HashMap<String, Vec<u8>> = HashMap::new();
        let mut vols = Vec::new();
        for (parts, data) in sorted {
            let (name, folder) = parts.split_last().expect("a path has a file name");
            // The game folder's own files, else the OPU folder holding this one (`base`'s subfolders too).
            let k = match folder {
                [] => dirs.len() - 1,
                _ => match prefixes.iter().position(|p| folder.starts_with(p)) {
                    Some(k) => k,
                    None => continue,
                },
            };
            let rel: PathBuf = parts[prefixes.get(k).map_or(0, Vec::len)..].iter().collect();
            // The first path within a layer (the paths come sorted), the layers in priority order.
            let key = name.to_ascii_lowercase();
            let wins = loose.get(&key).is_none_or(|(l, _)| *l > k);
            if wins {
                loose.insert(key.clone(), (k, rel));
            }
            if folder.is_empty() && Path::new(name).extension().is_some_and(|e| e.eq_ignore_ascii_case("vol")) {
                if wins {
                    contents.remove(&key);
                }
                let vol = VolArchive::parse(data).map_err(|e| Error::Invalid(format!("{name}: {e}")))?;
                vols.push((name.clone(), vol));
            } else if wins {
                contents.insert(key, data);
            }
        }
        let files = contents
            .into_iter()
            .map(|(key, data)| {
                let (k, rel) = &loose[&key];
                (dirs[*k].join(rel), data)
            })
            .collect();
        static INSTANCES: AtomicU64 = AtomicU64::new(0);
        let key = PathBuf::from(format!("<files in memory {}>", INSTANCES.fetch_add(1, Ordering::Relaxed)));
        Ok(Self { root: PathBuf::new(), dirs, loose, vols, memory: Some(Memory { files, key }) })
    }

    /// Opens `dir`, else [`default_game_dir`](crate::default_game_dir); an error names the folder.
    pub fn open_game_dir(dir: Option<PathBuf>) -> Result<Self, Error> {
        let dir = dir.unwrap_or_else(crate::default_game_dir);
        Self::open(&dir).map_err(|e| Error::Invalid(format!("opening game folder {}: {e}", dir.display())))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Reads and parses a map (a name like `cm01.map`, or a path); a parse error names where the map came from.
    pub fn read_map(&self, name: &str) -> Result<crate::Map, Error> {
        let (data, source) = self.read(name)?;
        crate::Map::parse(&data).map_err(|e| Error::Invalid(format!("parsing {source}: {e}")))
    }

    /// What a per-install cache keys on ([`crate::cache::FolderCache`]): the game folder for a folder on disk, a key of
    /// this instance's own for files from memory (whose [`Self::root`] is always empty).
    pub fn cache_key(&self) -> &Path {
        self.memory.as_ref().map_or(&self.root, |m| &m.key)
    }

    /// Reads `name`: a bare file name like `cm01.map`, or a path: for a folder on disk one that exists on disk, for
    /// files from memory one [`Self::loose_path`] gave (`/` or `\\` separated).
    pub fn read(&self, name: &str) -> Result<(Vec<u8>, Source), Error> {
        let as_path = Path::new(name);
        match &self.memory {
            None if as_path.components().count() > 1 && as_path.is_file() => {
                let data = fs::read(as_path).map_err(|source| io_err(as_path, source))?;
                return Ok((data, Source::Loose(as_path.to_path_buf())));
            }
            Some(_) => {
                let path: PathBuf = memory_path(name).unwrap_or_default().iter().collect();
                if path.components().count() > 1
                    && let Some(data) = self.memory_file(&path)
                {
                    return Ok((data.to_vec(), Source::Loose(path)));
                }
            }
            None => {}
        }
        if self.loose_path(name).is_some() {
            let (data, path) = self.read_loose(name)?;
            return Ok((data, Source::Loose(path)));
        }
        for (archive, vol) in &self.vols {
            if let Some(entry) = vol.find(name) {
                let source = Source::Vol { archive: archive.clone(), name: entry.name.clone() };
                return Ok((vol.data(entry)?.into_owned(), source));
            }
        }
        Err(Error::NotFound(name.to_string()))
    }

    /// Reads the loose file `name` (a bare file name) resolves to, not `.vol` contents, with its path
    /// ([`Self::loose_path`]).
    pub fn read_loose(&self, name: &str) -> Result<(Vec<u8>, PathBuf), Error> {
        let path = self.loose_path(name).ok_or_else(|| Error::NotFound(name.to_string()))?;
        let data = match &self.memory {
            None => fs::read(&path).map_err(|source| io_err(&path, source))?,
            Some(_) => self.memory_file(&path).ok_or_else(|| Error::NotFound(name.to_string()))?.to_vec(),
        };
        Ok((data, path))
    }

    /// The loose file `name` resolves to, if any (for files too big to read whole, like `op2.clm`). For files from
    /// memory, a path relative to the game folder with no file on disk behind it.
    pub fn loose_path(&self, name: &str) -> Option<PathBuf> {
        self.loose.get(&name.to_ascii_lowercase()).map(|(dir, rel)| self.dirs[*dir].join(rel))
    }

    /// Every loose file the lookups can resolve to: one per file name, the one that wins (OPU's `base` over its
    /// `maps` over the game folder). In no particular order.
    pub fn loose_files(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.loose.values().map(|(dir, rel)| self.dirs[*dir].join(rel))
    }

    /// Every distinct `.map` file name available, sorted.
    pub fn map_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .loose
            .values()
            .filter_map(|(_, p)| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .chain(self.vols.iter().flat_map(|(_, v)| v.entries().iter().map(|e| e.name.clone())))
            .filter(|n| n.to_ascii_lowercase().ends_with(".map"))
            .collect();
        names.sort_by_key(|n| n.to_ascii_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        names
    }

    pub fn vols(&self) -> impl Iterator<Item = (&str, &VolArchive)> {
        self.vols.iter().map(|(n, v)| (n.as_str(), v))
    }

    /// The bytes of the file held in memory at `path` ([`Self::loose_path`]'s form): a loose file, or an archive in
    /// the game folder.
    fn memory_file(&self, path: &Path) -> Option<&[u8]> {
        let memory = self.memory.as_ref()?;
        if let Some(data) = memory.files.get(path) {
            return Some(data);
        }
        self.vols.iter().find(|(n, _)| Path::new(n) == path).and_then(|(_, v)| v.memory_bytes())
    }
}

/// A path given to [`GameFiles::from_memory`] (or [`GameFiles::read`] on one) as its components: `/` or `\\`
/// separated, without empty or `.` components; an error for a `..`.
fn memory_path(path: &str) -> Result<Vec<String>, Error> {
    let parts: Vec<String> =
        path.split(['/', '\\']).filter(|c| !c.is_empty() && *c != ".").map(str::to_string).collect();
    if parts.iter().any(|c| c == "..") {
        return Err(Error::Invalid(format!("{path}: a path into the game folder can't hold `..`")));
    }
    Ok(parts)
}

/// The folder `name` directly under `parent` among `paths` (each a file's path components), matched as
/// [`crate::install::resolve_ci`] matches on disk: the exact spelling, else the first spelling in any case (in sorted
/// order here, in the listing's order on disk). A folder is there when a file is below it.
fn folder_ci<'a>(paths: impl Iterator<Item = &'a Vec<String>>, parent: &[String], name: &str) -> Option<String> {
    let want = name.to_lowercase();
    let mut found: Option<&String> = None;
    for path in paths.filter(|p| p.len() > parent.len() + 1 && p.starts_with(parent)) {
        let dir = &path[parent.len()];
        if dir == name {
            return Some(dir.clone());
        }
        if found.is_none() && dir.to_lowercase() == want {
            found = Some(dir);
        }
    }
    found.cloned()
}

/// The file `name` in `dir` itself (not OPU's overrides), matched case-insensitively as Windows would: installs mix
/// cases (`OP2Shell.dll`, `op2shres.dll`, `e01.dll`) and a case-sensitive filesystem keeps them.
pub fn find_in_dir(dir: &Path, name: &str) -> Result<PathBuf, Error> {
    let entries = fs::read_dir(dir).map_err(|source| io_err(dir, source))?;
    entries
        .flatten()
        .find(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(name))
        .map(|e| e.path())
        .ok_or_else(|| Error::Invalid(format!("{name} not found in {}", dir.display())))
}

/// Indexes the files in `dir` (in `top`, folder `k` of [`GameFiles::dirs`]) by lowercase name, keeping the first.
fn index_dir(top: &Path, dir: &Path, k: usize, recursive: bool, out: &mut HashMap<String, (usize, PathBuf)>) {
    for (path, is_dir) in read_dir_sorted(dir) {
        if is_dir {
            if recursive {
                index_dir(top, &path, k, true, out);
            }
        } else if let (Some(name), Ok(rel)) = (path.file_name(), path.strip_prefix(top)) {
            out.entry(name.to_string_lossy().to_ascii_lowercase()).or_insert_with(|| (k, rel.to_path_buf()));
        }
    }
}

/// A folder's entries, sorted, each with whether it is a folder. The listing gives the type on most systems (no stat
/// per file: indexing a game folder is part of every mission start); a link is followed.
fn read_dir_sorted(dir: &Path) -> Vec<(PathBuf, bool)> {
    let mut paths: Vec<(PathBuf, bool)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| {
            let path = e.path();
            let is_dir = match e.file_type() {
                Ok(t) if !t.is_symlink() => t.is_dir(),
                _ => path.is_dir(),
            };
            (path, is_dir)
        })
        .collect();
    paths.sort();
    paths
}

fn io_err(path: &Path, source: std::io::Error) -> Error {
    Error::Io { path: path.display().to_string(), source }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// OPU's `base` and `maps` are found in any case (an install copied from Windows onto a case-sensitive
    /// filesystem), and `base` still overrides `maps`, which overrides the game folder.
    #[test]
    fn opu_folders_in_any_case() {
        let root = std::env::temp_dir().join(format!("op2-game-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("OPU/BASE/Sub")).unwrap();
        fs::create_dir_all(root.join("OPU/Maps")).unwrap();
        fs::write(root.join("OPU/BASE/Sub/Language.INI"), b"base").unwrap();
        fs::write(root.join("OPU/Maps/language.ini"), b"maps").unwrap();
        fs::write(root.join("OPU/Maps/X.MAP"), b"map").unwrap();
        fs::write(root.join("x.map"), b"game").unwrap();
        let files = GameFiles::open(&root).unwrap();
        let read = |n: &str| files.read(n).map(|(d, _)| d);
        assert_eq!(read("language.ini").unwrap(), b"base");
        assert_eq!(read("x.map").unwrap(), b"map");
        let _ = fs::remove_dir_all(&root);
    }

    /// The same tree read from memory and from a folder answers every lookup alike: OPU's folders in any case and their
    /// order, loose files over `.vol` contents, archives in path order, file names in any case, and files no lookup
    /// reaches.
    #[test]
    fn from_memory_reads_as_on_disk() {
        let vol = |files: &[(&str, &[u8])]| crate::vol::tests::build(files);
        let tree: Vec<(&str, Vec<u8>)> = vec![
            ("Outpost2.exe", b"exe".to_vec()),
            ("x.map", b"game x".to_vec()),
            ("g.map", b"game g".to_vec()),
            ("MAPS.VOL", vol(&[("a.map", b"maps a"), ("B.txt", b"b"), ("X.MAP", b"maps x"), ("c.map", b"maps c")])),
            ("art.vol", vol(&[("A.MAP", b"art a"), ("d.bmp", b"art d")])),
            ("OPU/base/Sub/Language.INI", b"base sub".to_vec()),
            ("OPU/base/a.ini", b"base a".to_vec()),
            ("OPU/base/z/A.INI", b"base z".to_vec()),
            ("OPU/Maps/language.ini", b"maps lang".to_vec()),
            ("OPU/Maps/C.map", b"opu maps c".to_vec()),
            ("OPU/Maps/G.MAP", b"opu maps g".to_vec()),
            ("OPU/Maps/deep/b.TXT", b"opu maps b".to_vec()),
            ("OPU/OPUPatch.dll", b"not looked at".to_vec()),
            ("OPU/saves/e.map", b"not looked at".to_vec()),
            ("other/f.map", b"not looked at".to_vec()),
        ];
        let root = std::env::temp_dir().join(format!("op2-game-files-memory-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, data) in &tree {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        }
        let disk = GameFiles::open(&root).unwrap();
        // Given in any order, with Windows separators for some.
        let given = tree.iter().rev().map(|(p, d)| (p.replace("OPU/Maps/", "OPU\\Maps\\"), d.clone()));
        let mem = GameFiles::from_memory(given).unwrap();

        let rel = |p: PathBuf| p.strip_prefix(&root).map(Path::to_path_buf).unwrap_or(p);
        // Paths compare in any case: on a case-insensitive file system a folder found on disk takes the spelling
        // looked for first, while files from memory keep the spelling given.
        let fold = |p: &Path| p.to_string_lossy().to_ascii_lowercase();
        let source = |s: Source| match s {
            Source::Loose(p) => Source::Loose(rel(p)).to_string().to_ascii_lowercase(),
            vol => vol.to_string(),
        };
        for name in [
            "language.ini", "A.ini", "x.map", "g.map", "a.map", "b.txt", "c.MAP", "d.bmp", "maps.vol", "Art.Vol",
            "outpost2.exe", "e.map", "f.map", "opupatch.dll", "none.map",
        ] {
            let (d, m) = (disk.read(name), mem.read(name));
            match (d, m) {
                (Ok((d, ds)), Ok((m, ms))) => assert_eq!((d, source(ds)), (m, source(ms)), "{name}"),
                (Err(Error::NotFound(_)), Err(Error::NotFound(_))) => {}
                (d, m) => panic!("{name}: {:?} and {:?}", d.map(|r| r.1), m.map(|r| r.1)),
            }
            assert_eq!(disk.loose_path(name).map(|p| fold(&rel(p))), mem.loose_path(name).map(|p| fold(&p)), "{name}");
            // The path loose_path gives reads the same file, with either separator.
            if let Some(path) = mem.loose_path(name) {
                let path = path.to_string_lossy().into_owned();
                for given in [path.replace('\\', "/"), path.replace('/', "\\")] {
                    assert_eq!(mem.read(&given).unwrap().0, mem.read(name).unwrap().0, "{given}");
                }
            }
        }
        let read = |n: &str| String::from_utf8(mem.read(n).unwrap().0).unwrap();
        let names = ["language.ini", "a.ini", "x.map", "g.map", "a.map", "b.txt", "c.map"];
        let want = ["base sub", "base a", "game x", "opu maps g", "maps a", "opu maps b", "opu maps c"];
        assert_eq!(names.map(read), want);
        assert_eq!(mem.read("maps.vol").unwrap().0, tree[3].1);
        // Only the files lookups resolve to are kept (an archive's bytes in its archive).
        let kept = mem.memory.as_ref().unwrap().files.len();
        assert_eq!(kept, mem.loose_files().count() - mem.vols().count());
        assert_eq!(disk.map_names(), mem.map_names());
        let mut loose: [Vec<String>; 2] =
            [disk.loose_files().map(|p| fold(&rel(p))).collect(), mem.loose_files().map(|p| fold(&p)).collect()];
        loose.iter_mut().for_each(|l| l.sort());
        assert_eq!(loose[0], loose[1]);
        assert_eq!(disk.vols().map(|(n, _)| n).collect::<Vec<_>>(), mem.vols().map(|(n, _)| n).collect::<Vec<_>>());
        assert_eq!(mem.root(), Path::new(""));
        assert_eq!(disk.cache_key(), root.as_path());
        let other = GameFiles::from_memory([("Outpost2.exe".to_string(), Vec::new())]).unwrap();
        assert_ne!(mem.cache_key(), other.cache_key());
        let _ = fs::remove_dir_all(&root);
    }

    /// The paths given to `from_memory`: `.` dropped, folders skipped, a later copy replacing the first; a `..`, a
    /// damaged archive and files without `Outpost2.exe` at the top (the picked folder's name left on) are errors.
    #[test]
    fn from_memory_paths() {
        let exe = || ("OUTPOST2.EXE".to_string(), b"exe".to_vec());
        let files = |more: &[(&str, &[u8])]| {
            GameFiles::from_memory([exe()].into_iter().chain(more.iter().map(|(p, d)| (p.to_string(), d.to_vec()))))
        };
        let given = files(&[("./a.map", b"1"), ("OPU/./maps/", b""), ("OPU\\maps\\", b""), ("./OPU/maps/b.map", b"b")]);
        let given = given.unwrap();
        assert_eq!(given.read("A.MAP").unwrap().0, b"1");
        assert_eq!(given.loose_path("b.map"), Some(["OPU", "maps", "b.map"].iter().collect()));
        assert_eq!(given.loose_files().count(), 3);
        let twice = files(&[("a.map", b"1"), ("a.map", b"2")]).unwrap();
        assert_eq!(twice.read("a.map").unwrap().0, b"2");

        assert!(matches!(files(&[("OPU/../a.map", b"1")]), Err(Error::Invalid(m)) if m.contains("..")));
        assert!(matches!(files(&[("maps.vol", b"not a vol")]), Err(Error::Invalid(m)) if m.starts_with("maps.vol: ")));
        let picked = GameFiles::from_memory([("Outpost 2/Outpost2.exe".to_string(), b"exe".to_vec())]);
        assert!(matches!(picked, Err(Error::Invalid(m)) if m.contains("Outpost2.exe")));
        assert!(GameFiles::from_memory([]).is_err());
    }

    /// A linked folder is indexed as a folder and a linked file as a file (the listing's own type is the link's).
    #[cfg(unix)]
    #[test]
    fn links_are_followed() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("op2-game-files-links-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let elsewhere = root.join("elsewhere");
        fs::create_dir_all(elsewhere.join("maps")).unwrap();
        fs::write(elsewhere.join("maps/linked.map"), b"linked").unwrap();
        fs::write(elsewhere.join("real.vol"), b"not a vol").unwrap();
        let game = root.join("game");
        fs::create_dir_all(game.join("OPU")).unwrap();
        symlink(elsewhere.join("maps"), game.join("OPU/maps")).unwrap();
        symlink(elsewhere.join("real.vol"), game.join("sheets.vol")).unwrap();
        assert_eq!(read_dir_sorted(&game), vec![(game.join("OPU"), true), (game.join("sheets.vol"), false)]);
        assert_eq!(read_dir_sorted(&game.join("OPU")), vec![(game.join("OPU/maps"), true)]);
        let maps = game.join("OPU/maps");
        let mut index = HashMap::new();
        index_dir(&maps, &maps, 0, true, &mut index);
        assert_eq!(index.get("linked.map"), Some(&(0, PathBuf::from("linked.map"))));
        // GameFiles::open takes the linked .vol as an archive (and fails on its bytes, as on any bad volume).
        assert!(GameFiles::open(&game).is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
