use super::cdn::{self, Cdn};
use super::{Chunk, DepotKey, FLAG_EXECUTABLE, FileEntry, Manifest, process_chunk};
use crate::local::SteamInstall;
use crate::paths;
use crate::vdf::{self, Kv};
use anyhow::{Context, Result, bail};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use steam_vent::Connection;
use tokio::sync::Semaphore;
use tracing::{info, warn};

const PARALLEL_CHUNKS: usize = 24;
const STAGING_SUFFIX: &str = ".kettle-part";

#[derive(Debug, Clone)]
pub struct DepotPick {
    pub depot: u32,
    pub gid: u64,
    pub dlc: Option<u32>,
}

/// Chooses the depots Steam itself would install for this OS, arch and language.
pub fn pick_depots(app: &Kv, os: &str, language: &str, branch: &str) -> Vec<DepotPick> {
    let Some(depots) = app.get("depots") else {
        return Vec::new();
    };
    depots
        .entries()
        .iter()
        .filter_map(|(id, d)| {
            let depot: u32 = id.parse().ok()?;
            if d.get("depotfromapp").is_some() || d.str_at("sharedinstall") == Some("1") {
                return None;
            }
            let cfg = d.get("config");
            let field = |k: &str| cfg.and_then(|c| c.str_at(k)).filter(|v| !v.is_empty());
            if field("oslist").is_some_and(|l| !l.split(',').any(|o| o.trim() == os)) {
                return None;
            }
            if field("osarch").is_some_and(|a| a != "64") {
                return None;
            }
            if field("language").is_some_and(|l| l != language) {
                return None;
            }
            if field("lowviolence") == Some("1") {
                return None;
            }
            let gid = [branch, "public"]
                .iter()
                .find_map(|b| {
                    d.str_at(&format!("manifests/{b}/gid"))
                        .or_else(|| d.str_at(&format!("manifests/{b}")))
                })?
                .parse()
                .ok()?;
            Some(DepotPick {
                depot,
                gid,
                dlc: d.u64_at("dlcappid").map(|v| v as u32),
            })
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct Job {
    pub appid: u32,
    pub name: String,
    pub library: PathBuf,
    pub install_dir: String,
    pub branch: String,
    pub build_id: u64,
    pub depots: Vec<DepotPick>,
    pub owner: u64,
}

impl Job {
    pub fn root(&self) -> PathBuf {
        self.library
            .join("steamapps/common")
            .join(&self.install_dir)
    }

    fn appmanifest(&self) -> PathBuf {
        self.library
            .join("steamapps")
            .join(format!("appmanifest_{}.acf", self.appid))
    }
}

/// Live counters a UI can read every frame without locking.
#[derive(Default)]
pub struct Progress {
    pub bytes_total: AtomicU64,
    pub bytes_done: AtomicU64,
    pub downloaded: AtomicU64,
    pub files_total: AtomicUsize,
    pub files_done: AtomicUsize,
    pub stage: Mutex<String>,
    pub cancel: AtomicBool,
}

impl Progress {
    fn stage(&self, s: impl Into<String>) {
        *self.stage.lock().unwrap() = s.into();
    }

    pub fn fraction(&self) -> f32 {
        let total = self.bytes_total.load(Ordering::Relaxed);
        if total == 0 {
            return 0.0;
        }
        self.bytes_done.load(Ordering::Relaxed) as f32 / total as f32
    }
}

struct FileWork {
    target: PathBuf,
    staging: PathBuf,
    entry: FileEntry,
    remaining: AtomicUsize,
}

struct DepotPlan {
    depot: u32,
    key: DepotKey,
    files: Vec<FileWork>,
    downloads: ChunkTargets,
}

/// Each unique chunk, keyed by its SHA-1, with every (file index, offset) it must be written to.
type ChunkTargets = HashMap<Vec<u8>, (Chunk, Vec<(usize, u64)>)>;

pub async fn run(conn: &Connection, cdn: &Cdn, job: &Job, progress: Arc<Progress>) -> Result<()> {
    let root = job.root();
    fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    let previous = previous_depots(&job.appmanifest());
    let mut installed: Vec<(u32, u64, u64, Option<u32>)> = Vec::new();
    let mut plans = Vec::new();
    let mut cleanup: Vec<(Manifest, Manifest)> = Vec::new();

    for pick in &job.depots {
        progress.stage(format!("Fetching depot {}", pick.depot));
        let key = match cdn::depot_key(conn, job.appid, pick.depot).await {
            Ok(k) => k,
            Err(e) if pick.dlc.is_some() => {
                info!(depot = pick.depot, "skipping unowned DLC depot: {e:#}");
                continue;
            }
            Err(e) => return Err(e),
        };
        let manifest = load_manifest(conn, cdn, job, pick, &key).await?;
        let old = previous
            .get(&pick.depot)
            .filter(|&&gid| gid != pick.gid)
            .and_then(|&gid| cached_manifest(pick.depot, gid, &key));
        installed.push((pick.depot, pick.gid, manifest.original_size, pick.dlc));
        if let Some(old) = &old {
            cleanup.push((manifest.clone(), old.clone()));
        }
        plans.push((key, manifest, old));
    }

    progress.stage("Checking files");
    let root_for_plan = root.clone();
    let progress_plan = progress.clone();
    let plans: Vec<DepotPlan> = tokio::task::spawn_blocking(move || {
        plans
            .into_iter()
            .map(|(key, manifest, old)| {
                plan_depot(&root_for_plan, key, &manifest, old.as_ref(), &progress_plan)
            })
            .collect::<Result<Vec<_>>>()
    })
    .await??;

    let need: u64 = plans
        .iter()
        .flat_map(|p| p.downloads.values())
        .map(|(c, targets)| c.original as u64 * targets.len() as u64)
        .sum();
    if let Some(free) = SteamInstall::free_space(&job.library)
        && free < need
    {
        bail!(
            "not enough space: need {} more, {} free",
            human(need),
            human(free)
        );
    }

    progress.stage("Downloading");
    for plan in &plans {
        download_depot(cdn, plan, &progress).await?;
    }

    progress.stage("Finishing");
    for (manifest, old) in &cleanup {
        remove_stale(&root, old, manifest);
    }
    write_appmanifest(job, &installed)?;
    progress.stage("Installed");
    Ok(())
}

async fn load_manifest(
    conn: &Connection,
    cdn: &Cdn,
    job: &Job,
    pick: &DepotPick,
    key: &DepotKey,
) -> Result<Manifest> {
    if let Some(m) = cached_manifest(pick.depot, pick.gid, key) {
        return Ok(m);
    }
    let (manifest, raw) = cdn
        .manifest(
            conn,
            job.appid,
            pick.depot,
            pick.gid,
            &job.branch,
            Some(key),
        )
        .await?;
    let _ = fs::write(manifest_cache_path(pick.depot, pick.gid), raw);
    Ok(manifest)
}

fn manifest_cache_path(depot: u32, gid: u64) -> PathBuf {
    paths::manifests().join(format!("{depot}_{gid}.zip"))
}

/// Finds a manifest in kettle's cache, or failing that in Steam's own depotcache.
fn cached_manifest(depot: u32, gid: u64, key: &DepotKey) -> Option<Manifest> {
    if let Ok(raw) = fs::read(manifest_cache_path(depot, gid))
        && let Ok(m) = Manifest::from_cdn_zip(&raw, Some(key))
    {
        return Some(m);
    }
    let steam = SteamInstall::discover()?;
    let raw = fs::read(
        steam
            .root
            .join(format!("depotcache/{depot}_{gid}.manifest")),
    )
    .ok()?;
    Manifest::from_sections(&raw, Some(key)).ok()
}

fn previous_depots(appmanifest: &Path) -> HashMap<u32, u64> {
    let Ok(text) = fs::read_to_string(appmanifest) else {
        return HashMap::new();
    };
    let kv = vdf::parse(&text);
    kv.path("AppState/InstalledDepots")
        .map(Kv::entries)
        .unwrap_or_default()
        .iter()
        .filter_map(|(id, d)| Some((id.parse().ok()?, d.u64_at("manifest")?)))
        .collect()
}

fn plan_depot(
    root: &Path,
    key: DepotKey,
    manifest: &Manifest,
    old: Option<&Manifest>,
    progress: &Progress,
) -> Result<DepotPlan> {
    let old_by_name: HashMap<String, &FileEntry> = old
        .map(|m| m.files.iter().map(|f| (f.name.to_lowercase(), f)).collect())
        .unwrap_or_default();
    let regular: Vec<&FileEntry> = manifest
        .files
        .iter()
        .filter(|f| !f.is_dir() && !f.is_symlink())
        .collect();
    progress
        .files_total
        .fetch_add(regular.len(), Ordering::Relaxed);
    progress
        .bytes_total
        .fetch_add(regular.iter().map(|f| f.size).sum(), Ordering::Relaxed);

    for f in manifest.files.iter().filter(|f| f.is_dir()) {
        fs::create_dir_all(root.join(f.unix_path()))?;
    }
    for f in manifest.files.iter().filter(|f| f.is_symlink()) {
        let link = root.join(f.unix_path());
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent)?;
        }
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(
            f.link_target
                .as_deref()
                .unwrap_or_default()
                .replace('\\', "/"),
            &link,
        )?;
    }

    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(16);
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, Option<Vec<usize>>)>> = Mutex::new(Vec::new());
    let first_error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = regular.get(i) else { break };
                    let old_entry = old_by_name.get(&file.name.to_lowercase()).copied();
                    match plan_file(root, file, old_entry, progress) {
                        Ok(missing) => results.lock().unwrap().push((i, missing)),
                        Err(e) => {
                            first_error.lock().unwrap().get_or_insert(e);
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = first_error.into_inner().unwrap() {
        return Err(e);
    }

    let mut files = Vec::new();
    let mut downloads = ChunkTargets::new();
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(i, _)| *i);
    for (i, missing) in results {
        let Some(missing) = missing else { continue };
        let entry = regular[i].clone();
        let idx = files.len();
        for &c in &missing {
            let chunk = &entry.chunks[c];
            downloads
                .entry(chunk.sha.clone())
                .or_insert_with(|| (chunk.clone(), Vec::new()))
                .1
                .push((idx, chunk.offset));
        }
        let target = root.join(entry.unix_path());
        files.push(FileWork {
            staging: staging_path(&target),
            target,
            remaining: AtomicUsize::new(missing.len()),
            entry,
        });
    }
    Ok(DepotPlan {
        depot: manifest.depot_id,
        key,
        files,
        downloads,
    })
}

fn staging_path(target: &Path) -> PathBuf {
    let mut s = target.as_os_str().to_owned();
    s.push(STAGING_SUFFIX);
    PathBuf::from(s)
}

/// Returns `None` when the file is already correct on disk, otherwise the chunks still to download.
///
/// Chunks are reused from, in order: a staging file left by an interrupted run, the installed
/// file at the same offset, and the installed file at the offset the previous manifest used.
fn plan_file(
    root: &Path,
    file: &FileEntry,
    old: Option<&FileEntry>,
    progress: &Progress,
) -> Result<Option<Vec<usize>>> {
    let target = root.join(file.unix_path());
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let done = |progress: &Progress| {
        progress.files_done.fetch_add(1, Ordering::Relaxed);
        progress.bytes_done.fetch_add(file.size, Ordering::Relaxed);
    };
    let on_disk = fs::metadata(&target)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len());
    if let Some(old) = old
        && old.sha_content == file.sha_content
        && on_disk == Some(file.size)
    {
        set_mode(&target, file)?;
        done(progress);
        return Ok(None);
    }
    if file.size == 0 || file.chunks.is_empty() {
        File::create(&target)?;
        set_mode(&target, file)?;
        done(progress);
        return Ok(None);
    }
    let existing = File::open(&target).ok();
    if on_disk == Some(file.size)
        && let Some(existing) = &existing
        && file
            .chunks
            .iter()
            .all(|c| region_matches(existing, c.offset, c))
    {
        set_mode(&target, file)?;
        done(progress);
        return Ok(None);
    }

    let staging = staging_path(&target);
    let staged = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&staging)?;
    let staged_fresh = staged.metadata()?.len() != file.size;
    if staged_fresh {
        staged.set_len(file.size)?;
    }
    let old_offsets: HashMap<&[u8], u64> = old
        .map(|o| {
            o.chunks
                .iter()
                .map(|c| (c.sha.as_slice(), c.offset))
                .collect()
        })
        .unwrap_or_default();
    let mut missing = Vec::new();
    for (i, c) in file.chunks.iter().enumerate() {
        if !staged_fresh && region_matches(&staged, c.offset, c) {
            progress
                .bytes_done
                .fetch_add(c.original as u64, Ordering::Relaxed);
            continue;
        }
        let reused = existing.as_ref().and_then(|src| {
            [Some(c.offset), old_offsets.get(c.sha.as_slice()).copied()]
                .into_iter()
                .flatten()
                .find_map(|off| read_verified(src, off, c))
        });
        match reused {
            Some(data) => {
                staged.write_all_at(&data, c.offset)?;
                progress
                    .bytes_done
                    .fetch_add(c.original as u64, Ordering::Relaxed);
            }
            None => missing.push(i),
        }
    }
    if missing.is_empty() {
        drop(staged);
        finalize(&staging, &target, file)?;
        progress.files_done.fetch_add(1, Ordering::Relaxed);
        return Ok(None);
    }
    Ok(Some(missing))
}

fn read_verified(file: &File, offset: u64, chunk: &Chunk) -> Option<Vec<u8>> {
    let mut buf = vec![0; chunk.original as usize];
    file.read_exact_at(&mut buf, offset).ok()?;
    (Sha1::digest(&buf).as_slice() == chunk.sha.as_slice()).then_some(buf)
}

fn region_matches(file: &File, offset: u64, chunk: &Chunk) -> bool {
    read_verified(file, offset, chunk).is_some()
}

fn set_mode(path: &Path, file: &FileEntry) -> Result<()> {
    if file.flags & FLAG_EXECUTABLE != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn finalize(staging: &Path, target: &Path, file: &FileEntry) -> Result<()> {
    fs::rename(staging, target)
        .with_context(|| format!("moving {} into place", target.display()))?;
    set_mode(target, file)
}

async fn download_depot(cdn: &Cdn, plan: &DepotPlan, progress: &Arc<Progress>) -> Result<()> {
    let sem = Arc::new(Semaphore::new(PARALLEL_CHUNKS));
    let plan_files: Arc<Vec<(PathBuf, PathBuf, FileEntry)>> = Arc::new(
        plan.files
            .iter()
            .map(|f| (f.staging.clone(), f.target.clone(), f.entry.clone()))
            .collect(),
    );
    let remaining: Arc<Vec<AtomicUsize>> = Arc::new(
        plan.files
            .iter()
            .map(|f| AtomicUsize::new(f.remaining.load(Ordering::Relaxed)))
            .collect(),
    );
    let mut tasks = tokio::task::JoinSet::new();
    for (chunk, targets) in plan.downloads.values() {
        if progress.cancel.load(Ordering::Relaxed) {
            break;
        }
        let permit = sem.clone().acquire_owned().await?;
        let (cdn, chunk, targets) = (cdn.clone(), chunk.clone(), targets.clone());
        let (key, depot) = (plan.key, plan.depot);
        let (files, remaining, progress) =
            (plan_files.clone(), remaining.clone(), progress.clone());
        tasks.spawn(async move {
            let _permit = permit;
            let raw = fetch_chunk(&cdn, depot, &chunk, &progress).await?;
            let _cpu = cpu_slots().acquire().await?;
            tokio::task::spawn_blocking(move || -> Result<()> {
                lower_thread_priority();
                let data = process_chunk(&key, &raw, &chunk)?;
                for &(idx, offset) in &targets {
                    let (staging, target, entry) = &files[idx];
                    OpenOptions::new()
                        .write(true)
                        .open(staging)?
                        .write_all_at(&data, offset)?;
                    progress
                        .bytes_done
                        .fetch_add(data.len() as u64, Ordering::Relaxed);
                    if remaining[idx].fetch_sub(1, Ordering::AcqRel) == 1 {
                        finalize(staging, target, entry)?;
                        progress.files_done.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(())
            })
            .await?
        });
        while let Some(done) = tasks.try_join_next() {
            done??;
        }
    }
    while let Some(done) = tasks.join_next().await {
        done??;
    }
    if progress.cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }
    Ok(())
}

/// Decompression (LZMA above all) can eat every core, so it is capped at one core less than the
/// machine has, leaving room for the UI or a game running alongside a download.
fn cpu_slots() -> &'static Semaphore {
    static SLOTS: std::sync::OnceLock<Semaphore> = std::sync::OnceLock::new();
    SLOTS.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Semaphore::new(cores.saturating_sub(1).max(1))
    })
}

/// Renices the current worker thread to 10 once, so the scheduler favours interactive work over it.
fn lower_thread_priority() {
    thread_local! {
        static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    DONE.with(|done| {
        if !done.get() {
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, 10);
            }
            done.set(true);
        }
    });
}

async fn fetch_chunk(cdn: &Cdn, depot: u32, chunk: &Chunk, progress: &Progress) -> Result<Vec<u8>> {
    let mut attempt = 0;
    loop {
        match cdn.chunk(depot, chunk).await {
            Ok(raw) => {
                progress
                    .downloaded
                    .fetch_add(raw.len() as u64, Ordering::Relaxed);
                return Ok(raw);
            }
            Err(e) if attempt < 4 => {
                warn!(chunk = chunk.id(), "retrying chunk: {e:#}");
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(500 << attempt)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

fn remove_stale(root: &Path, old: &Manifest, new: &Manifest) {
    let keep: HashSet<String> = new
        .files
        .iter()
        .map(|f| f.unix_path().to_lowercase())
        .collect();
    let mut dirs = Vec::new();
    for f in &old.files {
        let rel = f.unix_path();
        if keep.contains(&rel.to_lowercase()) {
            continue;
        }
        let path = root.join(&rel);
        if f.is_dir() {
            dirs.push(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        let _ = fs::remove_dir(d);
    }
}

/// Writes the appmanifest Steam reads, keeping any keys Steam put there itself.
fn write_appmanifest(job: &Job, installed: &[(u32, u64, u64, Option<u32>)]) -> Result<()> {
    let path = job.appmanifest();
    let mut state = fs::read_to_string(&path)
        .ok()
        .and_then(|t| vdf::parse(&t).get("AppState").cloned())
        .unwrap_or(Kv::Obj(Vec::new()));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let size: u64 = installed.iter().map(|d| d.2).sum();
    let s = |v: String| Kv::Str(v);
    state.set("appid", s(job.appid.to_string()));
    state.set("universe", s("1".into()));
    state.set("name", s(job.name.clone()));
    state.set("StateFlags", s("4".into()));
    state.set("installdir", s(job.install_dir.clone()));
    state.set("LastUpdated", s(now.to_string()));
    state.set("SizeOnDisk", s(size.to_string()));
    state.set("buildid", s(job.build_id.to_string()));
    state.set("TargetBuildID", s(job.build_id.to_string()));
    if job.owner != 0 {
        state.set("LastOwner", s(job.owner.to_string()));
    }
    for key in [
        "BytesToDownload",
        "BytesDownloaded",
        "BytesToStage",
        "BytesStaged",
    ] {
        state.set(key, s("0".into()));
    }
    state.set("UpdateResult", s("0".into()));
    state.set("AutoUpdateBehavior", s("0".into()));
    let depots = installed
        .iter()
        .map(|&(depot, gid, size, dlc)| {
            let mut items = vec![
                ("manifest".to_string(), s(gid.to_string())),
                ("size".to_string(), s(size.to_string())),
            ];
            if let Some(dlc) = dlc {
                items.push(("dlcappid".to_string(), s(dlc.to_string())));
            }
            (depot.to_string(), Kv::Obj(items))
        })
        .collect();
    state.set("InstalledDepots", Kv::Obj(depots));
    if state.get("UserConfig").is_none() {
        state.set(
            "UserConfig",
            Kv::Obj(vec![("language".into(), s("english".into()))]),
        );
    }
    if job.branch != "public" {
        let mut cfg = state
            .get("UserConfig")
            .cloned()
            .unwrap_or(Kv::Obj(Vec::new()));
        cfg.set("BetaKey", s(job.branch.clone()));
        state.set("UserConfig", cfg);
    }
    let tmp = path.with_extension("acf.kettle-tmp");
    fs::write(&tmp, state.to_text("AppState"))?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}
