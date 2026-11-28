use crate::library::{art_cache_path, art_url};
use crate::local::SteamInstall;
use egui::{ColorImage, Context, TextureHandle, TextureOptions};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};

const MAX_TEXTURES: usize = 360;
const DECODE_THREADS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Capsule,
    Hero,
    Logo,
}

type Key = (u32, Kind);

#[derive(Clone)]
struct Request {
    key: Key,
    asset: String,
    fallback: Option<String>,
    max_width: u32,
}

enum Slot {
    Loading,
    Ready(TextureHandle),
    Missing,
}

/// Decodes covers off the UI thread, newest request first, and keeps a bounded set of GPU textures.
pub struct Art {
    slots: HashMap<Key, (Slot, u64)>,
    frame: u64,
    queue: Arc<(Mutex<Vec<Request>>, Condvar)>,
    results: Receiver<(Key, Option<ColorImage>)>,
}

impl Art {
    pub fn new(ctx: &Context, steam_root: Option<PathBuf>) -> Self {
        let queue: Arc<(Mutex<Vec<Request>>, Condvar)> = Arc::default();
        let (tx, results) = channel();
        let http = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .ok();
        for i in 0..DECODE_THREADS {
            let (queue, tx, ctx, root, http) = (queue.clone(), tx.clone(), ctx.clone(), steam_root.clone(), http.clone());
            std::thread::Builder::new()
                .name(format!("kettle-art-{i}"))
                .spawn(move || worker(&queue, &tx, &ctx, root.as_deref(), http.as_ref()))
                .expect("spawn art worker");
        }
        Self { slots: HashMap::new(), frame: 0, queue, results }
    }

    /// Uploads finished decodes and evicts textures not drawn recently; call once per frame.
    pub fn begin_frame(&mut self, ctx: &Context) {
        self.frame += 1;
        let mut uploaded = 0;
        while let Ok((key, image)) = self.results.try_recv() {
            let slot = match image {
                Some(img) => Slot::Ready(ctx.load_texture(
                    format!("art-{}-{:?}", key.0, key.1),
                    img,
                    TextureOptions::LINEAR,
                )),
                None => Slot::Missing,
            };
            let used = self.slots.get(&key).map_or(self.frame, |s| s.1);
            self.slots.insert(key, (slot, used));
            uploaded += 1;
            if uploaded >= 24 {
                ctx.request_repaint();
                break;
            }
        }
        let ready = self.slots.values().filter(|(s, _)| matches!(s, Slot::Ready(_))).count();
        if ready > MAX_TEXTURES {
            let mut by_age: Vec<(Key, u64)> = self
                .slots
                .iter()
                .filter(|(_, (s, _))| matches!(s, Slot::Ready(_)))
                .map(|(k, (_, used))| (*k, *used))
                .collect();
            by_age.sort_by_key(|(_, used)| *used);
            for (key, _) in by_age.into_iter().take(ready - MAX_TEXTURES) {
                self.slots.remove(&key);
            }
        }
    }

    /// Returns the texture if ready; otherwise queues it and returns `None` until it arrives.
    pub fn get(
        &mut self,
        appid: u32,
        kind: Kind,
        asset: &str,
        fallback: Option<&str>,
        max_width: u32,
    ) -> Option<TextureHandle> {
        let key = (appid, kind);
        let frame = self.frame;
        if let Some((slot, used)) = self.slots.get_mut(&key) {
            *used = frame;
            return match slot {
                Slot::Ready(t) => Some(t.clone()),
                Slot::Loading | Slot::Missing => None,
            };
        }
        self.slots.insert(key, (Slot::Loading, frame));
        let (lock, cv) = &*self.queue;
        let mut q = lock.lock().unwrap();
        q.retain(|r| r.key != key);
        q.push(Request {
            key,
            asset: asset.to_string(),
            fallback: fallback.map(str::to_string),
            max_width,
        });
        cv.notify_one();
        None
    }

    pub fn is_missing(&self, appid: u32, kind: Kind) -> bool {
        matches!(self.slots.get(&(appid, kind)), Some((Slot::Missing, _)))
    }
}

fn worker(
    queue: &(Mutex<Vec<Request>>, Condvar),
    tx: &Sender<(Key, Option<ColorImage>)>,
    ctx: &Context,
    steam_root: Option<&std::path::Path>,
    http: Option<&reqwest::blocking::Client>,
) {
    let steam = steam_root.map(|r| SteamInstall::at(r.to_path_buf()));
    loop {
        let req = {
            let (lock, cv) = queue;
            let mut q = lock.lock().unwrap();
            while q.is_empty() {
                q = cv.wait(q).unwrap();
            }
            q.pop().unwrap()
        };
        let image = [Some(req.asset.as_str()), req.fallback.as_deref()]
            .into_iter()
            .flatten()
            .find_map(|asset| load(steam.as_ref(), http, req.key.0, asset))
            .and_then(|bytes| decode(&bytes, req.max_width));
        if tx.send((req.key, image)).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

/// Reads artwork from Steam's own cache, then kettle's, then the Steam CDN (saving what it fetched).
fn load(steam: Option<&SteamInstall>, http: Option<&reqwest::blocking::Client>, appid: u32, asset: &str) -> Option<Vec<u8>> {
    if let Some(steam) = steam {
        let direct = steam.root.join(format!("appcache/librarycache/{appid}/{asset}"));
        if let Ok(b) = std::fs::read(&direct) {
            return Some(b);
        }
        let base = asset.rsplit('/').next().unwrap_or(asset);
        if let Some(p) = steam.cached_art(appid, base)
            && let Ok(b) = std::fs::read(p)
        {
            return Some(b);
        }
    }
    let cached = art_cache_path(appid, asset);
    if let Ok(b) = std::fs::read(&cached) {
        return (!b.is_empty()).then_some(b);
    }
    let res = http?.get(art_url(appid, asset)).send().ok()?;
    if res.status().as_u16() == 404 {
        let _ = std::fs::create_dir_all(cached.parent()?);
        let _ = std::fs::write(&cached, b"");
        return None;
    }
    let bytes = res.error_for_status().ok()?.bytes().ok()?.to_vec();
    let _ = std::fs::create_dir_all(cached.parent()?);
    let _ = std::fs::write(&cached, &bytes);
    Some(bytes)
}

fn decode(bytes: &[u8], max_width: u32) -> Option<ColorImage> {
    let img = image::load_from_memory(bytes).ok()?;
    let img = if img.width() > max_width {
        let h = (img.height() as u64 * max_width as u64 / img.width() as u64) as u32;
        img.resize_exact(max_width, h.max(1), image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    Some(ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}
