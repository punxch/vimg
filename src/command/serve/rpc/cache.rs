use super::{JPEG, PreviewRun, Source, source::require_plain};
use crate::command::{CaptureBackendPolicy, serve::vcs_for_job};
use anyhow::ensure;
use image::{ImageFormat, ImageReader};
use serde_json::json;
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File},
    hash::{DefaultHasher, Hash, Hasher},
    io::{Cursor, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

const PROFILE: &str = "jpeg-3x3-h160-n9-f1-ffmpeg-v1";
const LIMIT: u64 = 512 * 1024 * 1024;
const MAX_IMAGE: u64 = 16 * 1024 * 1024;

pub(super) fn session_root(path: &Path) -> anyhow::Result<PathBuf> {
    ensure!(path.is_absolute());
    let metadata = fs::symlink_metadata(path)?;
    require_plain(&metadata)?;
    ensure!(metadata.is_dir());
    let root = path.canonicalize()?;
    let lock = root.join(".gridthumb.lock");
    if let Ok(meta) = fs::symlink_metadata(lock) {
        require_plain(&meta)?;
        ensure!(meta.is_file());
    }
    Ok(root)
}

fn directory(path: &Path) -> anyhow::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = fs::symlink_metadata(path)?;
    require_plain(&meta)?;
    ensure!(meta.is_dir());
    Ok(())
}

fn digest(data: impl Hash) -> String {
    let mut hasher = DefaultHasher::new();
    data.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn read_limited(path: &Path, max: u64) -> anyhow::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    require_plain(&meta)?;
    ensure!(meta.is_file() && meta.len() <= max);
    let mut data = Vec::new();
    File::open(path)?.take(max + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 == meta.len());
    Ok(data)
}

#[derive(Clone)]
pub(super) struct Artifact {
    pub(super) relative_path: String,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) hit: bool,
}

struct Entry {
    key: String,
    bytes: u64,
}

enum Manifest {
    Verify,
    Publish,
}

impl Entry {
    fn relative_path(&self) -> String {
        format!("assets/{}/grid.jpg", self.key)
    }

    fn validate_grid(&mut self, dir: &Path, action: Manifest) -> anyhow::Result<Artifact> {
        let bytes = read_limited(&dir.join("grid.jpg"), MAX_IMAGE)?;
        ensure!(bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9]));
        let reader = || ImageReader::with_format(Cursor::new(&bytes), ImageFormat::Jpeg);
        let (width, height) = reader().into_dimensions()?;
        ensure!(width > 0 && width <= 8192 && height == 480 && width % 3 == 0);
        reader().decode()?;
        let manifest = json!({"profile":PROFILE,"key":self.key,"format":JPEG,
            "width":width,"height":height,"bytes":bytes.len(),"digest":digest(&bytes)})
        .to_string();
        let path = dir.join("manifest.json");
        let hit = matches!(action, Manifest::Verify);
        if hit {
            ensure!(read_limited(&path, 4096)? == manifest.as_bytes());
        } else {
            let tmp = dir.join("manifest.tmp");
            let mut file = File::create_new(&tmp)?;
            file.write_all(manifest.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(tmp, path)?;
        }
        self.bytes = (bytes.len() + manifest.len()) as u64;
        Ok(Artifact {
            relative_path: self.relative_path(),
            width,
            height,
            hit,
        })
    }
}

pub(super) struct Cache {
    assets: PathBuf,
    lru: VecDeque<Entry>,
}

impl Cache {
    pub(super) fn open(root: PathBuf) -> anyhow::Result<Self> {
        let assets = root.join("assets");
        directory(&assets)?;
        let mut entries = Vec::new();
        for item in fs::read_dir(&assets)? {
            let item = item?;
            let key = item.file_name().to_string_lossy().into_owned();
            if key.len() != 16 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let dir = item.path();
            directory(&dir)?;
            for file in fs::read_dir(&dir)? {
                let file = file?;
                let name = file.file_name();
                let name = name.to_string_lossy();
                if name == "manifest.tmp"
                    || name.starts_with(".grid.") && name.ends_with(".tmp.jpg")
                {
                    fs::remove_file(file.path())?;
                }
            }
            let mut bytes = 0;
            let mut modified = SystemTime::UNIX_EPOCH;
            for name in ["grid.jpg", "manifest.json"] {
                if let Ok(meta) = fs::symlink_metadata(dir.join(name)) {
                    require_plain(&meta)?;
                    bytes += meta.len();
                    modified = modified.max(meta.modified()?);
                }
            }
            entries.push((modified, Entry { key, bytes }));
        }
        entries.sort_by_key(|(time, _)| *time);
        let lru = entries.into_iter().map(|(_, entry)| entry).collect();
        let mut cache = Self { assets, lru };
        cache.trim(&HashSet::new())?;
        Ok(cache)
    }

    fn trim(&mut self, pinned: &HashSet<String>) -> anyhow::Result<()> {
        let mut size: u64 = self.lru.iter().map(|entry| entry.bytes).sum();
        while size > LIMIT {
            let Some(index) = self
                .lru
                .iter()
                .position(|e| !pinned.contains(&e.relative_path()))
            else {
                break;
            };
            let entry = &self.lru[index];
            let dir = self.assets.join(&entry.key);
            directory(&dir)?;
            for name in ["manifest.json", "grid.jpg"] {
                remove(&dir.join(name))?;
            }
            fs::remove_dir(dir)?;
            size -= entry.bytes;
            self.lru.remove(index);
        }
        Ok(())
    }

    pub(super) fn render(
        &mut self,
        source: &Source,
        run: &PreviewRun,
        pinned: &HashSet<String>,
    ) -> Result<Artifact, &'static str> {
        if !source.current() {
            return Err("source_changed");
        }
        let result = self.load_or_create(source, run, pinned);
        if !source.current() {
            return Err("source_changed");
        }
        result.map_err(|_| "decode_failed")
    }

    fn load_or_create(
        &mut self,
        source: &Source,
        run: &PreviewRun,
        pinned: &HashSet<String>,
    ) -> anyhow::Result<Artifact> {
        directory(&self.assets)?;
        let key = digest((PROFILE, source));
        let dir = self.assets.join(&key);
        directory(&dir)?;
        self.lru.retain(|e| e.key != key);
        let mut entry = Entry { key, bytes: 0 };
        let result = entry.validate_grid(&dir, Manifest::Verify).or_else(|_| {
            remove(&dir.join("manifest.json"))?;
            remove(&dir.join("manifest.tmp"))?;
            let path = dir.join("grid.jpg");
            remove(&path)?;
            ensure!(!run.is_cancelled());
            let media = source.probe(run)?;
            let mut vcs = vcs_for_job(
                &source.path,
                &path,
                Some(&media),
                CaptureBackendPolicy::Ffmpeg,
            );
            vcs.args.number = 9;
            vcs.args.ignore_start = Default::default();
            vcs.args.capture_frames = Some(1);
            vcs.args.local_only = true;
            vcs.args.capture_time.seconds = 1.5_f32.min(media.duration_s.unwrap() / 9.);
            vcs.run_with_control(run)?;
            ensure!(source.current());
            entry.validate_grid(&dir, Manifest::Publish)
        });
        if result.is_err() {
            remove(&dir.join("manifest.tmp"))?;
            remove(&dir.join("grid.jpg"))?;
            let _ = fs::remove_dir(&dir);
            return result;
        }
        let key = entry.key.clone();
        self.lru.push_back(entry);
        self.trim(pinned)?;
        ensure!(self.lru.back().is_some_and(|e| e.key == key));
        result
    }
}

fn remove(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
