use crate::library::{art_cache_path, art_url};
use crate::local::SteamInstall;
use egui::{ColorImage, Context, TextureHandle, TextureOptions};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};

const MAX_TEXTURES: usize = 360;
const MAX_DECODE_THREADS: usize = 6;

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
        let threads = std::thread::available_parallelism()
            .map_or(2, |n| n.get() / 2)
            .clamp(2, MAX_DECODE_THREADS);
        for i in 0..threads {
            let (queue, tx, ctx, root) =
                (queue.clone(), tx.clone(), ctx.clone(), steam_root.clone());
            std::thread::Builder::new()
                .name(format!("kettle-art-{i}"))
                .spawn(move || worker(&queue, &tx, &ctx, root.as_deref()))
                .expect("spawn art worker");
        }
        Self {
            slots: HashMap::new(),
            frame: 0,
            queue,
            results,
        }
    }

    /// Uploads finished decodes and evicts textures not drawn recently; call once per frame.
    pub fn begin_frame(&mut self, ctx: &Context) -> usize {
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
        let ready = self
            .slots
            .values()
            .filter(|(s, _)| matches!(s, Slot::Ready(_)))
            .count();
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
        uploaded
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

    pub fn pending(&self) -> usize {
        self.slots
            .values()
            .filter(|(s, _)| matches!(s, Slot::Loading))
            .count()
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
        let image = thumbnail(steam.as_ref(), &req);
        if tx.send((req.key, image)).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

/// Built on first use: loading TLS roots costs ~10 ms, and most covers never touch the network.
fn http() -> Option<&'static reqwest::blocking::Client> {
    static CLIENT: std::sync::OnceLock<Option<reqwest::blocking::Client>> =
        std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .ok()
        })
        .as_ref()
}

/// Widths snap to 64 px steps so resizing the window reuses thumbnails instead of decoding again.
fn snap_width(width: u32) -> u32 {
    width.div_ceil(64).max(2) * 64
}

fn thumb_path(req: &Request, asset: &str, width: u32) -> PathBuf {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in asset.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    crate::paths::thumbs().join(format!(
        "{}-{:?}-{width}-{h:016x}.qoi",
        req.key.0, req.key.1
    ))
}

/// Serves a cover from the QOI thumbnail cache (~20x faster than decoding the source), building
/// the thumbnail from the full image the first time.
fn thumbnail(steam: Option<&SteamInstall>, req: &Request) -> Option<ColorImage> {
    let width = snap_width(req.max_width);
    let assets = [Some(req.asset.as_str()), req.fallback.as_deref()];
    for asset in assets.into_iter().flatten() {
        let path = thumb_path(req, asset, width);
        if let Ok(data) = std::fs::read(&path)
            && let Ok((header, rgba)) = qoi::decode_to_vec(&data)
        {
            return Some(ColorImage::from_rgba_unmultiplied(
                [header.width as usize, header.height as usize],
                &rgba,
            ));
        }
        let Some(bytes) = load(steam, true, req.key.0, asset) else {
            continue;
        };
        let image = decode(&bytes, width)?;
        let rgba: Vec<u8> = image
            .pixels
            .iter()
            .flat_map(|c| c.to_srgba_unmultiplied())
            .collect();
        if let Ok(encoded) = qoi::encode_to_vec(&rgba, image.size[0] as u32, image.size[1] as u32) {
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, encoded).is_ok() {
                let _ = std::fs::rename(tmp, &path);
            }
        }
        return Some(image);
    }
    None
}

/// Reads artwork from Steam's own cache, then kettle's, then the Steam CDN (saving what it fetched).
pub(crate) fn load(
    steam: Option<&SteamInstall>,
    network: bool,
    appid: u32,
    asset: &str,
) -> Option<Vec<u8>> {
    if let Some(steam) = steam {
        let direct = steam
            .root
            .join(format!("appcache/librarycache/{appid}/{asset}"));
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
    if !network {
        return None;
    }
    let res = http()?.get(art_url(appid, asset)).send().ok()?;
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

pub(crate) fn decode(bytes: &[u8], max_width: u32) -> Option<ColorImage> {
    let img = if bytes.starts_with(&[0xFF, 0xD8]) {
        decode_jpeg_scaled(bytes, max_width).or_else(|| image::load_from_memory(bytes).ok())?
    } else {
        image::load_from_memory(bytes).ok()?
    };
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

/// Decodes a JPEG at the smallest DCT scale (1/8 to 1/1) still at least `max_width` wide, so a
/// 600x900 cover shown at 150 px decodes a quarter of the pixels.
fn decode_jpeg_scaled(bytes: &[u8], max_width: u32) -> Option<image::DynamicImage> {
    let mut dec = jpeg_decoder::Decoder::new(bytes);
    dec.read_info().ok()?;
    let info = dec.info()?;
    let want_h = (info.height as u64 * max_width as u64 / info.width.max(1) as u64) as u16;
    let (w, h) = dec
        .scale(max_width.min(u16::MAX as u32) as u16, want_h.max(1))
        .ok()?;
    let pixels = dec.decode().ok()?;
    let (w, h) = (w as u32, h as u32);
    match dec.info()?.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            image::RgbImage::from_raw(w, h, pixels).map(image::DynamicImage::ImageRgb8)
        }
        jpeg_decoder::PixelFormat::L8 => {
            image::GrayImage::from_raw(w, h, pixels).map(image::DynamicImage::ImageLuma8)
        }
        _ => None,
    }
}
