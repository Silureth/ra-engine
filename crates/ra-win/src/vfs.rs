//! The game's view of the file system.
//!
//! Paths are resolved inside the game folder, ignoring case, drive letters
//! and the DVD/hard-disk path variants the game builds. Writes to the game
//! data go to an in-memory overlay (the game writes video headers and
//! settings back into its own files) and new files live in memory.
//!
//! The one exception is the save folder: when [`Vfs::save_dir`] is set,
//! files under `SAVEGAME\` are read from and written to that folder on
//! disk, as the original does (the player points it at the game's own
//! `SAVEGAME` folder; headless runs leave it unset).

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Folders searched by file name when the game's own path doesn't resolve.
const DATA_DIRS: &[&str] = &["", "Resource", "Dataa", "Datav", "SAVEGAME"];

pub enum Backing {
    /// A file on disk; `writable` only for files in the save folder.
    Disk { file: File, size: u64, key: String, writable: bool },
    Memory { key: String },
}

pub struct OpenFile {
    pub backing: Backing,
    pub pos: u64,
}

#[derive(Default)]
pub struct Vfs {
    pub game: PathBuf,
    /// Written ranges of disk files, by key (lower-case path).
    overlays: HashMap<String, Vec<(u64, Vec<u8>)>>,
    /// Files that exist only in memory, by key.
    memory: HashMap<String, Vec<u8>>,
    /// Paths the game deleted (hidden from then on).
    deleted: Vec<String>,
    pub opened: Vec<String>,
    /// Where `SAVEGAME\*` files really live (None: in memory only).
    pub save_dir: Option<PathBuf>,
}

pub fn key_of(name: &str) -> String {
    let n = name.replace('/', "\\");
    let n = if n.len() >= 2 && n.as_bytes()[1] == b':' { &n[2..] } else { &n[..] };
    n.trim_start_matches('\\').to_ascii_lowercase()
}

/// The file name of a save-folder path (`SAVEGAME\X`), if it is one.
fn save_name(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("savegame\\")?;
    (!rest.is_empty() && !rest.contains('\\')).then_some(rest)
}

impl Vfs {
    /// The disk path of a save file: an existing file of that name (any
    /// case), else the name as the game spelled it.
    fn save_path(&self, name: &str) -> Option<PathBuf> {
        let dir = self.save_dir.as_ref()?;
        let key = key_of(name);
        let base = save_name(&key)?;
        if let Some(p) = Self::resolve_in(dir, base) {
            return Some(p);
        }
        let spelled = name.replace('/', "\\");
        Some(dir.join(spelled.rsplit('\\').next().unwrap_or(base)))
    }

    pub fn new(game: PathBuf) -> Vfs {
        let mut v = Vfs { game, ..Default::default() };
        // The game insists on this marker file in its folder and deletes it.
        v.memory.insert(key_of("RESOURCE.CFG"), Vec::new());
        v
    }

    /// Finds `rel` (backslash separated, any case) under `dir`.
    fn resolve_in(dir: &Path, rel: &str) -> Option<PathBuf> {
        let mut cur = dir.to_path_buf();
        for part in rel.split('\\').filter(|p| !p.is_empty() && *p != ".") {
            let lower = part.to_ascii_lowercase();
            let found = std::fs::read_dir(&cur).ok()?.flatten().find(|e| {
                e.file_name().to_string_lossy().to_ascii_lowercase() == lower
            })?;
            cur = found.path();
        }
        Some(cur)
    }

    /// The disk path of a game path, if the file exists.
    pub fn disk_path(&self, name: &str) -> Option<PathBuf> {
        let key = key_of(name);
        if self.deleted.contains(&key) {
            return None;
        }
        if let Some(p) = Self::resolve_in(&self.game, &key) {
            return Some(p);
        }
        let base = key.rsplit('\\').next()?;
        DATA_DIRS.iter().find_map(|d| {
            let p = Self::resolve_in(&self.game.join(d), base)?;
            p.is_file().then_some(p)
        })
    }

    pub fn exists(&self, name: &str) -> Option<bool> {
        if let Some(p) = self.save_path(name) {
            return p.exists().then(|| p.is_dir());
        }
        let key = key_of(name);
        if self.memory.contains_key(&key) {
            return Some(false);
        }
        self.disk_path(name).map(|p| p.is_dir())
    }

    /// Opens a file. `create` makes a new empty in-memory file (truncating),
    /// `must_exist` fails when it doesn't exist.
    pub fn open(&mut self, name: &str, create: bool, must_exist: bool) -> Option<OpenFile> {
        self.open_mode(name, create, must_exist, false)
    }

    /// Like [`Vfs::open`]; `write` asks for write access (only honoured on
    /// disk in the save folder).
    pub fn open_mode(&mut self, name: &str, create: bool, must_exist: bool, write: bool) -> Option<OpenFile> {
        let key = key_of(name);
        self.opened.push(name.to_string());
        if let Some(path) = self.save_path(name) {
            let exists = path.is_file();
            if !exists && must_exist && !create {
                return None;
            }
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(write || create || !exists)
                .create(create || !exists)
                .truncate(create)
                .open(&path)
                .ok()?;
            let size = file.metadata().ok()?.len();
            let writable = write || create || !exists;
            return Some(OpenFile { backing: Backing::Disk { file, size, key, writable }, pos: 0 });
        }
        if create {
            self.deleted.retain(|d| *d != key);
            self.overlays.remove(&key);
            self.memory.insert(key.clone(), Vec::new());
            return Some(OpenFile { backing: Backing::Memory { key }, pos: 0 });
        }
        if self.memory.contains_key(&key) {
            return Some(OpenFile { backing: Backing::Memory { key }, pos: 0 });
        }
        match self.disk_path(name) {
            Some(p) if p.is_file() => {
                let file = File::open(&p).ok()?;
                let size = file.metadata().ok()?.len();
                // Overlays belong to the file, whatever path reached it.
                let key = p.to_string_lossy().to_lowercase();
                Some(OpenFile { backing: Backing::Disk { file, size, key, writable: false }, pos: 0 })
            }
            _ if must_exist => None,
            _ => {
                self.memory.insert(key.clone(), Vec::new());
                Some(OpenFile { backing: Backing::Memory { key }, pos: 0 })
            }
        }
    }

    pub fn size(&self, f: &OpenFile) -> u64 {
        match &f.backing {
            Backing::Disk { size, key, .. } => {
                let ext = self.overlays.get(key).into_iter().flatten();
                ext.map(|(o, d)| o + d.len() as u64).fold(*size, u64::max)
            }
            Backing::Memory { key } => self.memory.get(key).map_or(0, |d| d.len() as u64),
        }
    }

    pub fn read(&mut self, f: &mut OpenFile, buf: &mut [u8]) -> usize {
        let pos = f.pos;
        let n = match &mut f.backing {
            Backing::Disk { file, key, writable, .. } => {
                let _ = writable;
                let mut n = 0;
                if file.seek(SeekFrom::Start(pos)).is_ok() {
                    while n < buf.len() {
                        match file.read(&mut buf[n..]) {
                            Ok(0) | Err(_) => break,
                            Ok(k) => n += k,
                        }
                    }
                }
                // Apply written ranges.
                for (o, d) in self.overlays.get(key).into_iter().flatten() {
                    let (a, b) = (pos.max(*o), (pos + buf.len() as u64).min(o + d.len() as u64));
                    if a < b {
                        buf[(a - pos) as usize..(b - pos) as usize]
                            .copy_from_slice(&d[(a - o) as usize..(b - o) as usize]);
                        n = n.max((b - pos) as usize);
                    }
                }
                n
            }
            Backing::Memory { key } => {
                let data = self.memory.get(key).map(|d| d.as_slice()).unwrap_or(&[]);
                let start = (pos as usize).min(data.len());
                let n = buf.len().min(data.len() - start);
                buf[..n].copy_from_slice(&data[start..start + n]);
                n
            }
        };
        f.pos += n as u64;
        n
    }

    pub fn write(&mut self, f: &mut OpenFile, data: &[u8]) -> usize {
        use std::io::Write;
        let pos = f.pos;
        match &mut f.backing {
            Backing::Disk { file, size, writable: true, .. } => {
                let ok = file.seek(SeekFrom::Start(pos)).is_ok() && file.write_all(data).is_ok();
                if !ok {
                    return 0;
                }
                *size = (*size).max(pos + data.len() as u64);
            }
            Backing::Disk { key, .. } => {
                self.overlays.entry(key.clone()).or_default().push((pos, data.to_vec()));
            }
            Backing::Memory { key } => {
                let m = self.memory.entry(key.clone()).or_default();
                let end = pos as usize + data.len();
                if m.len() < end {
                    m.resize(end, 0);
                }
                m[pos as usize..end].copy_from_slice(data);
            }
        }
        f.pos += data.len() as u64;
        data.len()
    }

    pub fn delete(&mut self, name: &str) -> bool {
        if let Some(p) = self.save_path(name) {
            return std::fs::remove_file(p).is_ok();
        }
        let key = key_of(name);
        let existed = self.memory.remove(&key).is_some() || self.disk_path(name).is_some();
        if existed {
            self.deleted.push(key);
        }
        existed
    }

    /// Names in a directory matching a `*`/`?` pattern (for FindFirstFile).
    pub fn list(&self, pattern: &str) -> Vec<(String, u64, bool)> {
        let key = key_of(pattern);
        let (dir, pat) = match key.rfind('\\') {
            Some(i) => (&key[..i], &key[i + 1..]),
            None => ("", &key[..]),
        };
        let mut out = Vec::new();
        let dir_path = match (&self.save_dir, dir) {
            (Some(s), "savegame") => Some(s.clone()),
            _ if dir.is_empty() => Some(self.game.clone()),
            _ => Self::resolve_in(&self.game, dir),
        };
        if let Some(d) = dir_path
            && let Ok(rd) = std::fs::read_dir(d) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let full = if dir.is_empty() { name.to_ascii_lowercase() } else { format!("{dir}\\{}", name.to_ascii_lowercase()) };
                    if wildcard(pat, &name.to_ascii_lowercase()) && !self.deleted.contains(&full) {
                        let md = e.metadata().ok();
                        out.push((name, md.as_ref().map_or(0, |m| m.len()), md.is_some_and(|m| m.is_dir())));
                    }
                }
            }
        for (k, data) in &self.memory {
            let (kd, kn) = match k.rfind('\\') {
                Some(i) => (&k[..i], &k[i + 1..]),
                None => ("", &k[..]),
            };
            if kd == dir && wildcard(pat, kn) && !out.iter().any(|(n, _, _)| n.eq_ignore_ascii_case(kn)) {
                out.push((kn.to_string(), data.len() as u64, false));
            }
        }
        out.sort();
        out
    }
}

fn wildcard(pat: &str, name: &str) -> bool {
    fn m(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => m(&p[1..], n) || (!n.is_empty() && m(p, &n[1..])),
            (Some(b'?'), Some(_)) => m(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => m(&p[1..], &n[1..]),
            _ => false,
        }
    }
    let pat = if pat == "*.*" { "*" } else { pat };
    m(pat.as_bytes(), name.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_drop_drives_and_case() {
        assert_eq!(key_of("D:\\DATAV\\DATAVB01.000"), "datav\\datavb01.000");
        assert_eq!(key_of("RESOURCE\\Resource.004"), "resource\\resource.004");
    }

    #[test]
    fn saves_go_to_the_save_folder_and_nothing_else_does() {
        let root = std::env::temp_dir().join(format!("ra-vfs-test-{}", std::process::id()));
        let game = root.join("game");
        let saves = root.join("saves");
        std::fs::create_dir_all(game.join("Resource")).unwrap();
        std::fs::create_dir_all(&saves).unwrap();
        std::fs::write(game.join("Resource").join("RESOURCE.000"), b"original").unwrap();

        let mut v = Vfs::new(game.clone());
        v.save_dir = Some(saves.clone());
        // A new save is written to disk under the game's spelling.
        let mut f = v.open_mode("SAVEGAME\\SAVEGAME.003", true, false, true).unwrap();
        assert_eq!(v.write(&mut f, b"slot three"), 10);
        drop(f);
        assert_eq!(std::fs::read(saves.join("SAVEGAME.003")).unwrap(), b"slot three");
        // It reads back, and lists.
        let mut f = v.open("savegame\\savegame.003", false, true).unwrap();
        let mut buf = [0u8; 10];
        assert_eq!(v.read(&mut f, &mut buf), 10);
        assert_eq!(&buf, b"slot three");
        assert_eq!(v.list("SAVEGAME\\SAVEGAME.*").len(), 1);
        // Game data written to stays untouched on disk.
        let mut d = v.open_mode("RESOURCE\\RESOURCE.000", false, true, true).unwrap();
        v.write(&mut d, b"XX");
        assert_eq!(std::fs::read(game.join("Resource").join("RESOURCE.000")).unwrap(), b"original");
        let mut d = v.open("RESOURCE.000", false, true).unwrap();
        let mut buf = [0u8; 8];
        v.read(&mut d, &mut buf);
        assert_eq!(&buf, b"XXiginal", "the overlay is visible to the game");
        // Erasing a save removes it.
        assert!(v.delete("SAVEGAME\\SAVEGAME.003"));
        assert!(!saves.join("SAVEGAME.003").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn without_a_save_folder_saves_stay_in_memory() {
        let root = std::env::temp_dir().join(format!("ra-vfs-mem-{}", std::process::id()));
        std::fs::create_dir_all(root.join("SAVEGAME")).unwrap();
        let mut v = Vfs::new(root.clone());
        let mut f = v.open_mode("SAVEGAME\\SAVEGAME.001", true, false, true).unwrap();
        v.write(&mut f, b"x");
        assert!(!root.join("SAVEGAME").join("SAVEGAME.001").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn wildcards() {
        assert!(wildcard("savegame.*", "savegame.001"));
        assert!(wildcard("*.*", "x"));
        assert!(!wildcard("a?c", "abcd"));
    }
}
