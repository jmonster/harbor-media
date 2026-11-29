//! A node's torrents on disk: `<root>/<infohash>/torrent` (the `.torrent`
//! with piece layers), `files/<path>` (the content, at its torrent path) and
//! `have` (the verified pieces, BEP 3 bitfield form).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use hm_core::bitfield::Bitfield;
use hm_core::merkle::Hash;
use hm_core::metainfo::{self, Metainfo};

#[derive(Clone)]
pub struct Store {
    root: PathBuf,
    open: Arc<Mutex<HashMap<PathBuf, Arc<File>>>>,
}

/// One stored torrent.
pub struct Entry {
    pub meta: Metainfo,
    pub have: Bitfield,
}

impl Store {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
        Ok(Self { root, open: Arc::default() })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn dir(&self, infohash: &Hash) -> PathBuf {
        self.root.join(metainfo::hex(infohash))
    }

    pub fn file_path(&self, meta: &Metainfo, file: usize) -> PathBuf {
        let mut p = self.dir(&meta.info.infohash).join("files");
        for c in &meta.info.files[file].path {
            p.push(c);
        }
        p
    }

    /// Every stored infohash.
    pub fn list(&self) -> Result<Vec<Hash>> {
        let mut out = Vec::new();
        for e in fs::read_dir(&self.root)? {
            let name = e?.file_name();
            if let Some(h) = name.to_str().and_then(metainfo::parse_hex::<32>) {
                out.push(h);
            }
        }
        out.sort();
        Ok(out)
    }

    pub fn load(&self, infohash: &Hash) -> Result<Option<Entry>> {
        let dir = self.dir(infohash);
        let Ok(bytes) = fs::read(dir.join("torrent")) else { return Ok(None) };
        let meta = Metainfo::parse(&bytes).context("stored torrent")?;
        if meta.info.infohash != *infohash {
            bail!("stored torrent {} has another infohash", metainfo::hex(infohash));
        }
        let n = meta.info.total_pieces() as usize;
        let have = fs::read(dir.join("have")).ok().and_then(|b| Bitfield::from_wire(&b, n)).unwrap_or_else(|| Bitfield::new(n));
        Ok(Some(Entry { meta, have }))
    }

    /// Creates an entry: writes the torrent and sizes every file (sparse).
    pub fn create(&self, meta: &Metainfo) -> Result<()> {
        let dir = self.dir(&meta.info.infohash);
        fs::create_dir_all(&dir)?;
        for i in 0..meta.info.files.len() {
            let path = self.file_path(meta, i);
            fs::create_dir_all(path.parent().unwrap())?;
            let f = OpenOptions::new().create(true).write(true).truncate(false).open(&path)?;
            if f.metadata()?.len() != meta.info.files[i].len {
                f.set_len(meta.info.files[i].len)?;
            }
        }
        write_atomic(&dir.join("torrent"), &meta.to_torrent())?;
        Ok(())
    }

    /// Updates the stored torrent (e.g. once piece layers became known).
    pub fn save_torrent(&self, meta: &Metainfo) -> Result<()> {
        write_atomic(&self.dir(&meta.info.infohash).join("torrent"), &meta.to_torrent())
    }

    pub fn save_have(&self, infohash: &Hash, have: &Bitfield) -> Result<()> {
        write_atomic(&self.dir(infohash).join("have"), &have.to_wire())
    }

    /// Puts existing content files in place: hard links where the filesystem
    /// allows, else copies. `sources[i]` is the file for `meta.info.files[i]`.
    pub fn import(&self, meta: &Metainfo, sources: &[PathBuf]) -> Result<()> {
        let dir = self.dir(&meta.info.infohash);
        for (i, src) in sources.iter().enumerate() {
            let dst = self.file_path(meta, i);
            fs::create_dir_all(dst.parent().unwrap())?;
            let _ = fs::remove_file(&dst);
            if fs::hard_link(src, &dst).is_err() {
                fs::copy(src, &dst).with_context(|| format!("copy {}", src.display()))?;
            }
        }
        fs::create_dir_all(&dir)?;
        write_atomic(&dir.join("torrent"), &meta.to_torrent())?;
        self.save_have(&meta.info.infohash, &Bitfield::full(meta.info.total_pieces() as usize))
    }

    pub fn remove(&self, infohash: &Hash) -> Result<()> {
        let dir = self.dir(infohash);
        self.open.lock().unwrap().retain(|p, _| !p.starts_with(&dir));
        fs::remove_dir_all(dir).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })?;
        Ok(())
    }

    fn handle(&self, path: PathBuf, write: bool) -> Result<Arc<File>> {
        let mut open = self.open.lock().unwrap();
        if let Some(f) = open.get(&path) {
            return Ok(f.clone());
        }
        let f = Arc::new(OpenOptions::new().read(true).write(write).open(&path).with_context(|| format!("open {}", path.display()))?);
        if open.len() > 256 {
            open.clear();
        }
        open.insert(path, f.clone());
        Ok(f)
    }

    pub fn read(&self, meta: &Metainfo, file: usize, offset: u64, len: usize) -> Result<Vec<u8>> {
        let f = self.handle(self.file_path(meta, file), true)?;
        let mut buf = vec![0; len];
        f.read_exact_at(&mut buf, offset)?;
        Ok(buf)
    }

    pub fn write(&self, meta: &Metainfo, file: usize, offset: u64, data: &[u8]) -> Result<()> {
        let f = self.handle(self.file_path(meta, file), true)?;
        f.write_all_at(data, offset)?;
        Ok(())
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("partial");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}
