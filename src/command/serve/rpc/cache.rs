use super::{
    PreviewRun, Source, Task,
    source::{probe_json, require_plain},
};
use crate::command::{CaptureBackendPolicy, serve::vcs_for_job};
use anyhow::{Context, ensure};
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

const LIMIT: u64 = 512 * 1024 * 1024;
const MAX_IMAGE: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Profile {
    id: &'static str,
    file: &'static str,
    pub(super) mime: &'static str,
}

pub(super) const STILL: Profile = Profile {
    id: "jpeg-3x3-h160-n9-f1-ffmpeg-v1",
    file: "grid.jpg",
    mime: "image/jpeg",
};
pub(super) const MOTION: Profile = Profile {
    id: "avif-3x3-h160-n9-f30-t1500ms-20fps-ffmpeg-svtav1-crf30-v1",
    file: "grid.avif",
    mime: "image/avif-sequence",
};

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
    pub(super) key: String,
    pub(super) profile: Profile,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) hit: bool,
}

impl Artifact {
    pub(super) fn relative_path(&self) -> String {
        format!("assets/{}/{}", self.key, self.profile.file)
    }
}

struct Entry {
    key: String,
    bytes: u64,
    verified_motion: Option<(String, u32, u32)>,
}

enum Manifest {
    Verify,
    Publish,
}

fn animation_dimensions(path: &Path, run: &PreviewRun) -> anyhow::Result<(u32, u32)> {
    let probe = probe_json(
        path,
        run,
        &[
            "-threads",
            "2",
            "-max_pixels",
            "3932160",
            "-select_streams",
            "v",
            "-show_entries",
            "stream=index,codec_name,width,height,time_base:frame=stream_index,pts,duration,width,height",
        ],
    )?;
    let frames = probe["frames"].as_array().context("Missing frames")?;
    for stream in probe["streams"].as_array().context("Missing streams")? {
        let track: Vec<_> = frames
            .iter()
            .filter(|frame| frame["stream_index"] == stream["index"])
            .collect();
        if stream["codec_name"] != "av1" || track.len() != 30 {
            continue;
        }
        let width = u32::try_from(stream["width"].as_u64().context("Missing width")?)?;
        let height = u32::try_from(stream["height"].as_u64().context("Missing height")?)?;
        let (num, den) = stream["time_base"]
            .as_str()
            .and_then(|tb| tb.split_once('/'))
            .context("Missing time base")?;
        let rate = 20 * u64::from(num.parse::<u32>()?);
        let scale = u64::from(den.parse::<u32>()?);
        ensure!(rate > 0 && scale > 0 && scale % rate == 0);
        let step = scale / rate;
        for (i, frame) in track.iter().enumerate() {
            ensure!(frame["width"] == width && frame["height"] == height);
            ensure!(frame["pts"] == i as u64 * step && frame["duration"] == step);
        }
        return Ok((width, height));
    }
    anyhow::bail!("Missing AVIF animation")
}

impl Entry {
    fn validate_grid(
        &mut self,
        dir: &Path,
        profile: Profile,
        action: Manifest,
        run: &PreviewRun,
    ) -> anyhow::Result<Artifact> {
        let grid = dir.join(profile.file);
        let bytes = read_limited(&grid, MAX_IMAGE)?;
        let hash = digest(&bytes);
        let hit = matches!(action, Manifest::Verify);
        let path = dir.join("manifest.json");
        let previous = hit.then(|| read_limited(&path, 4096)).transpose()?;
        let (width, height) = if profile == STILL {
            ensure!(bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9]));
            let reader = || ImageReader::with_format(Cursor::new(&bytes), ImageFormat::Jpeg);
            let (width, height) = reader().into_dimensions()?;
            ensure!(width > 0 && width <= 8192 && height == 480 && width % 3 == 0);
            reader().decode()?;
            (width, height)
        } else {
            ensure!(bytes.get(4..12) == Some(b"ftypavis".as_slice()));
            let (width, height) = match &self.verified_motion {
                Some((verified, width, height)) if *verified == hash => (*width, *height),
                _ => animation_dimensions(&grid, run)?,
            };
            ensure!(width > 0 && width <= 8192 && height == 480 && width % 3 == 0);
            self.verified_motion = Some((hash.clone(), width, height));
            (width, height)
        };
        let manifest = json!({"profile":profile.id,"key":self.key,"format":profile.mime,
            "width":width,"height":height,"bytes":bytes.len(),"digest":hash})
        .to_string();
        if let Some(previous) = previous {
            ensure!(previous == manifest.as_bytes());
        } else {
            let tmp = dir.join("manifest.tmp");
            let mut file = File::create_new(&tmp)?;
            file.write_all(manifest.as_bytes())?;
            file.sync_all()?;
            drop(file);
            run.begin_publication()?;
            fs::rename(tmp, path)?;
        }
        self.bytes = (bytes.len() + manifest.len()) as u64;
        Ok(Artifact {
            key: self.key.clone(),
            profile,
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
                    || name.starts_with(".grid.")
                        && (name.ends_with(".tmp.jpg") || name.ends_with(".tmp.avif"))
                {
                    fs::remove_file(file.path())?;
                }
            }
            let mut bytes = 0;
            let mut modified = SystemTime::UNIX_EPOCH;
            for name in [STILL.file, MOTION.file, "manifest.json"] {
                if let Ok(meta) = fs::symlink_metadata(dir.join(name)) {
                    require_plain(&meta)?;
                    bytes += meta.len();
                    modified = modified.max(meta.modified()?);
                }
            }
            entries.push((
                modified,
                Entry {
                    key,
                    bytes,
                    verified_motion: None,
                },
            ));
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
            let Some(index) = self.lru.iter().position(|e| !pinned.contains(&e.key)) else {
                break;
            };
            let entry = &self.lru[index];
            let dir = self.assets.join(&entry.key);
            directory(&dir)?;
            for name in ["manifest.json", STILL.file, MOTION.file] {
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
        task: Task,
        run: &PreviewRun,
        pinned: &HashSet<String>,
    ) -> Result<Artifact, &'static str> {
        if !source.current() {
            return Err("source_changed");
        }
        let result = self.load_or_create(source, task, run, pinned);
        if !source.current() {
            return Err("source_changed");
        }
        result.map_err(|_| "decode_failed")
    }

    fn cached(
        &mut self,
        source: &Source,
        profile: Profile,
        run: &PreviewRun,
    ) -> anyhow::Result<Artifact> {
        let key = digest((profile.id, source));
        let index = self
            .lru
            .iter()
            .position(|e| e.key == key)
            .context("Cache miss")?;
        let dir = self.assets.join(key);
        directory(&dir)?;
        let hit = self.lru[index].validate_grid(&dir, profile, Manifest::Verify, run)?;
        let entry = self.lru.remove(index).unwrap();
        self.lru.push_back(entry);
        Ok(hit)
    }

    fn load_or_create(
        &mut self,
        source: &Source,
        task: Task,
        run: &PreviewRun,
        pinned: &HashSet<String>,
    ) -> anyhow::Result<Artifact> {
        directory(&self.assets)?;
        if task == Task::Auto
            && let Ok(hit) = self.cached(source, MOTION, run)
        {
            return Ok(hit);
        }
        let profile = if task == Task::Upgrade { MOTION } else { STILL };
        if let Ok(hit) = self.cached(source, profile, run) {
            return Ok(hit);
        }
        ensure!(!run.is_cancelled());
        let key = digest((profile.id, source));
        let dir = self.assets.join(&key);
        directory(&dir)?;
        self.lru.retain(|e| e.key != key);
        let mut entry = Entry {
            key,
            bytes: 0,
            verified_motion: None,
        };
        let result = (|| -> anyhow::Result<_> {
            remove(&dir.join("manifest.json"))?;
            remove(&dir.join("manifest.tmp"))?;
            let path = dir.join(profile.file);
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
            vcs.args.local_only = true;
            if profile == STILL {
                vcs.args.capture_frames = Some(1);
                vcs.args.capture_time.seconds = 1.5_f32.min(media.duration_s.unwrap() / 9.);
            }
            vcs.run_with_control(run)?;
            ensure!(source.current());
            entry.validate_grid(&dir, profile, Manifest::Publish, run)
        })();
        if result.is_err() {
            remove(&dir.join("manifest.tmp"))?;
            remove(&dir.join(profile.file))?;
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
