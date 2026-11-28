use crate::depot::{self, Chunk, DepotKey, Manifest};
use crate::paths;
use anyhow::{Context, Result, bail};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub fn run(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("fetch") => {
            let appid: u32 = args
                .get(1)
                .context("usage: bench fetch <appid> <os> <MB>")?
                .parse()?;
            let os = args.get(2).map(String::as_str).unwrap_or("linux");
            let mb: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(200);
            tokio::runtime::Runtime::new()?.block_on(fetch(appid, os, mb))
        }
        Some("chunks") => chunks(),
        Some("art") => art(),
        Some("library") => library(),
        Some("lzma") => lzma(
            args.get(1)
                .context("usage: bench lzma <file.lzma> <size>")?,
            args.get(2).and_then(|s| s.parse().ok()),
        ),
        Some("connect") => tokio::runtime::Runtime::new()?.block_on(connect()),
        Some("thumbs") => thumbs(),
        Some("ui") => ui(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(3000)),
        Some("cdn") => tokio::runtime::Runtime::new()?.block_on(cdn()),
        _ => bail!("usage: kettle bench [fetch|chunks]"),
    }
}

fn fixture_dir() -> PathBuf {
    paths::cache().join("bench")
}

/// Saves a depot key, its manifest and the first few hundred MB of raw chunks for offline benchmarks.
async fn fetch(appid: u32, os: &str, mb: u64) -> Result<()> {
    let conn = crate::net::connect().await?;
    let app = crate::net::pics::apps(&conn, &[appid], &HashMap::new())
        .await?
        .into_iter()
        .next()
        .context("no product info")?;
    let picks = crate::depot::install::pick_depots(&app.kv, os, "english", "public");
    let cdn = crate::depot::cdn::Cdn::discover(&conn).await?;
    let mut budget = mb << 20;
    for pick in picks {
        let Ok(key) = crate::depot::cdn::depot_key(&conn, appid, pick.depot).await else {
            continue;
        };
        let (manifest, raw) = cdn
            .manifest(&conn, appid, pick.depot, pick.gid, "public", Some(&key))
            .await?;
        let dir = fixture_dir().join(pick.depot.to_string());
        std::fs::create_dir_all(dir.join("chunks"))?;
        std::fs::write(dir.join("key"), key)?;
        std::fs::write(dir.join("manifest.zip"), raw)?;
        let mut seen = std::collections::HashSet::new();
        let chunks: Vec<Chunk> = manifest
            .files
            .iter()
            .flat_map(|f| f.chunks.iter().cloned())
            .filter(|c| seen.insert(c.sha.clone()))
            .collect();
        let mut tasks = tokio::task::JoinSet::new();
        for c in chunks {
            if budget < c.compressed as u64 {
                break;
            }
            budget -= c.compressed as u64;
            let (cdn, dir, depot) = (cdn.clone(), dir.clone(), pick.depot);
            tasks.spawn(async move {
                let path = dir.join("chunks").join(c.id());
                if !path.exists() {
                    let raw = cdn.chunk(depot, &c).await?;
                    std::fs::write(path, raw)?;
                }
                anyhow::Ok(())
            });
            while tasks.len() >= 24 {
                tasks.join_next().await.context("join")???;
            }
        }
        while let Some(r) = tasks.join_next().await {
            r??;
        }
        println!("depot {} saved to {}", pick.depot, dir.display());
        if budget == 0 {
            break;
        }
    }
    Ok(())
}

struct Fixture {
    key: DepotKey,
    chunks: Vec<(Chunk, Vec<u8>)>,
}

fn load_fixtures() -> Result<Vec<Fixture>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(fixture_dir())
        .context("run `kettle bench fetch` first")?
        .flatten()
    {
        let dir = e.path();
        let key: DepotKey = std::fs::read(dir.join("key"))?
            .try_into()
            .map_err(|_| anyhow::anyhow!("bad key"))?;
        let manifest =
            Manifest::from_cdn_zip(&std::fs::read(dir.join("manifest.zip"))?, Some(&key))?;
        let by_id: HashMap<String, Chunk> = manifest
            .files
            .iter()
            .flat_map(|f| f.chunks.iter().map(|c| (c.id(), c.clone())))
            .collect();
        let mut chunks = Vec::new();
        for c in std::fs::read_dir(dir.join("chunks"))?.flatten() {
            let id = c.file_name().to_string_lossy().to_string();
            if let Some(chunk) = by_id.get(&id) {
                chunks.push((chunk.clone(), std::fs::read(c.path())?));
            }
        }
        out.push(Fixture { key, chunks });
    }
    Ok(out)
}

fn mbps(bytes: u64, d: Duration) -> f64 {
    bytes as f64 / 1_048_576.0 / d.as_secs_f64()
}

/// Times every stage of chunk processing on saved fixtures, single-threaded and across all cores.
fn chunks() -> Result<()> {
    let fixtures = load_fixtures()?;
    let all: Vec<(&DepotKey, &Chunk, &Vec<u8>)> = fixtures
        .iter()
        .flat_map(|f| f.chunks.iter().map(move |(c, d)| (&f.key, c, d)))
        .collect();
    let original: u64 = all.iter().map(|(_, c, _)| c.original as u64).sum();
    let compressed: u64 = all.iter().map(|(_, _, d)| d.len() as u64).sum();
    let mut codecs: HashMap<&str, (usize, u64)> = HashMap::new();
    let mut t_decrypt = Duration::ZERO;
    let mut t_decompress: HashMap<&str, Duration> = HashMap::new();
    let mut t_adler = Duration::ZERO;
    let mut t_sha = Duration::ZERO;
    for (key, chunk, data) in &all {
        let t = Instant::now();
        let plain = depot::symmetric_decrypt(key, data)?;
        t_decrypt += t.elapsed();
        let codec = if plain.starts_with(b"VSZa") {
            "zstd"
        } else if plain.starts_with(b"VZa") {
            "lzma"
        } else {
            "zip"
        };
        let e = codecs.entry(codec).or_default();
        e.0 += 1;
        e.1 += chunk.original as u64;
        let t = Instant::now();
        let out = depot::decompress(&plain, chunk.original as usize)?;
        *t_decompress.entry(codec).or_default() += t.elapsed();
        let t = Instant::now();
        let sum = depot::adler32_zero(&out);
        t_adler += t.elapsed();
        assert_eq!(sum, chunk.checksum, "checksum mismatch");
        let t = Instant::now();
        let digest = Sha1::digest(&out);
        t_sha += t.elapsed();
        assert_eq!(digest.as_slice(), chunk.sha.as_slice(), "sha mismatch");
    }
    println!(
        "{} chunks, {:.0} MB original, {:.0} MB compressed",
        all.len(),
        original as f64 / 1_048_576.0,
        compressed as f64 / 1_048_576.0
    );
    for (codec, (n, bytes)) in &codecs {
        let d = t_decompress[codec];
        println!(
            "  {codec:5} {n:5} chunks {:8.1} MB/s decompress",
            mbps(*bytes, d)
        );
    }
    println!("  decrypt   {:8.1} MB/s", mbps(compressed, t_decrypt));
    println!("  adler32   {:8.1} MB/s", mbps(original, t_adler));
    println!("  sha1      {:8.1} MB/s", mbps(original, t_sha));
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let t = Instant::now();
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((key, chunk, data)) = all.get(i) else {
                        break;
                    };
                    depot::process_chunk(key, data, chunk).expect("process");
                }
            });
        }
    });
    let d = t.elapsed();
    let single: Duration = t_decrypt + t_decompress.values().sum::<Duration>() + t_adler;
    println!("pipeline 1 thread {:8.1} MB/s", mbps(original, single));
    println!(
        "pipeline {threads} threads {:8.1} MB/s ({:.0} ms)",
        mbps(original, d),
        d.as_secs_f64() * 1000.0
    );
    Ok(())
}

/// Downloads the same 64 fixture chunks from every content server, 16 at a time, and ranks them.
async fn cdn() -> Result<()> {
    let dir = fixture_dir().join("896661");
    let ids: Vec<String> = std::fs::read_dir(dir.join("chunks"))?
        .flatten()
        .take(64)
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    let conn = crate::net::connect().await?;
    let cdn = crate::depot::cdn::Cdn::discover(&conn).await?;
    let all: Vec<String> = std::fs::read_dir(dir.join("chunks"))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    for parallel in [24usize, 64] {
        let start = Instant::now();
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(parallel));
        let mut tasks = tokio::task::JoinSet::new();
        for id in &all {
            let (cdn, id, sem) = (cdn.clone(), id.clone(), sem.clone());
            tasks.spawn(async move {
                let _p = sem.acquire().await;
                let chunk = Chunk {
                    sha: hex::decode(&id).unwrap_or_default(),
                    checksum: 0,
                    offset: 0,
                    original: 0,
                    compressed: 0,
                };
                cdn.chunk(896661, &chunk)
                    .await
                    .map(|b| b.len())
                    .unwrap_or(0)
            });
        }
        let mut bytes = 0u64;
        while let Some(r) = tasks.join_next().await {
            bytes += r? as u64;
        }
        println!(
            "adaptive pool, {parallel} in flight: {:.1} MB/s over {} chunks",
            mbps(bytes, start.elapsed()),
            all.len()
        );
    }
    if std::env::var_os("PER_HOST").is_none() {
        return Ok(());
    }
    for host in cdn.hosts() {
        let start = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(16));
        for id in &ids {
            let (cdn, host, id, sem) = (cdn.clone(), host.clone(), id.clone(), sem.clone());
            tasks.spawn(async move {
                let _p = sem.acquire().await;
                cdn.get_from(&host, &format!("depot/896661/chunk/{id}"))
                    .await
                    .map(|b| b.len())
            });
        }
        let mut bytes = 0u64;
        let mut errors = 0;
        while let Some(r) = tasks.join_next().await {
            match r? {
                Ok(n) => bytes += n as u64,
                Err(_) => errors += 1,
            }
        }
        let d = start.elapsed();
        println!("{host:60} {:7.1} MB/s {errors} errors", mbps(bytes, d));
    }
    Ok(())
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn report(label: &str, mut times: Vec<f64>) {
    times.sort_by(f64::total_cmp);
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    println!(
        "{label:28} mean {mean:6.2} ms  p50 {:6.2}  p95 {:6.2}  max {:6.2}",
        percentile(&times, 0.5),
        percentile(&times, 0.95),
        times[times.len() - 1]
    );
}

/// Drives the real UI headlessly with `n` games: settle, scroll the grid, type a search, idle.
fn ui(n: usize) -> Result<()> {
    use egui::{
        Event, Key, Modifiers, MouseWheelSource, MouseWheelUnit, Pos2, RawInput, Rect, TouchPhase,
        vec2,
    };
    let steam = crate::local::SteamInstall::discover();
    let t = Instant::now();
    let real = crate::library::build(steam.as_ref(), &crate::library::Cache::load(), None);
    let build_ms = t.elapsed().as_secs_f64() * 1000.0;
    let mut games = Vec::with_capacity(n);
    for i in 0..n {
        let mut g = real[i % real.len()].clone();
        if i >= real.len() {
            g.name = format!("{} {}", g.name, i / real.len());
            g.search_key = g.name.to_lowercase();
            g.sort_key = g.search_key.clone();
        }
        games.push(g);
    }
    games.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
    println!(
        "library::build of {} real games: {build_ms:.2} ms; synthetic library: {n}",
        real.len()
    );

    let ctx = egui::Context::default();
    let mut app = crate::ui::KettleApp::headless(&ctx, games, crate::settings::Settings::default());
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0));
    let start = Instant::now();
    let frame = |events: Vec<Event>, app: &mut crate::ui::KettleApp| -> f64 {
        let input = RawInput {
            screen_rect: Some(screen),
            time: Some(start.elapsed().as_secs_f64()),
            events,
            ..Default::default()
        };
        let t = Instant::now();
        app.tick(&ctx);
        let out = ctx.run_ui(input, |ui| app.draw(ui));
        let _ = ctx.tessellate(out.shapes, out.pixels_per_point);
        t.elapsed().as_secs_f64() * 1000.0
    };
    let first = frame(vec![], &mut app);
    println!("first frame (fonts, layout):  {first:.2} ms");
    for _ in 0..120 {
        frame(vec![Event::PointerMoved(Pos2::new(400.0, 400.0))], &mut app);
        std::thread::sleep(Duration::from_millis(16));
    }
    let idle: Vec<f64> = (0..120).map(|_| frame(vec![], &mut app)).collect();
    report("idle frame", idle);
    let wheel = |dy: f32| Event::MouseWheel {
        unit: MouseWheelUnit::Point,
        delta: vec2(0.0, dy),
        phase: TouchPhase::Move,
        source: MouseWheelSource::Wheel,
        modifiers: Modifiers::default(),
    };
    let scroll: Vec<f64> = (0..600)
        .map(|i| {
            frame(
                vec![
                    Event::PointerMoved(Pos2::new(400.0, 400.0)),
                    wheel(if i < 300 { -60.0 } else { 60.0 }),
                ],
                &mut app,
            )
        })
        .collect();
    report("scroll frame", scroll);
    let mut peak = 0.0f32;
    for _ in 0..200 {
        frame(
            vec![Event::PointerMoved(Pos2::new(400.0, 400.0)), wheel(-120.0)],
            &mut app,
        );
        peak = peak.max(
            ctx.data(|d| d.get_temp::<f32>(egui::Id::unique("grid_offset")))
                .unwrap_or(0.0),
        );
    }
    println!("grid scrolled to {peak:.0} px (proves the wheel reached the grid)");
    let keys: Vec<f64> = (0..60)
        .map(|i| {
            frame(
                vec![Event::Key {
                    key: Key::ArrowDown,
                    physical_key: None,
                    pressed: i % 2 == 0,
                    repeat: false,
                    modifiers: Modifiers::default(),
                }],
                &mut app,
            )
        })
        .collect();
    report("arrow-key frame", keys);
    frame(
        vec![Event::Key {
            key: Key::Slash,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::default(),
        }],
        &mut app,
    );
    frame(vec![], &mut app);
    let typing: Vec<f64> = "call of"
        .chars()
        .map(|c| frame(vec![Event::Text(c.to_string())], &mut app))
        .collect();
    report("search keystroke frame", typing);
    Ok(())
}

/// Times loading and decoding every library cover at grid size, the work behind the first screen.
fn art() -> Result<()> {
    let steam = crate::local::SteamInstall::discover();
    let games = crate::library::build(steam.as_ref(), &crate::library::Cache::load(), None);
    let mut files = Vec::new();
    let t = Instant::now();
    for g in &games {
        let asset = g
            .meta
            .as_ref()
            .map(|m| m.capsule.clone())
            .unwrap_or_else(|| "library_600x900.jpg".into());
        if let Some(bytes) = crate::ui::art::load(steam.as_ref(), false, g.appid, &asset) {
            files.push(bytes);
        }
    }
    let read = t.elapsed();
    let t = Instant::now();
    let mut px = 0usize;
    let mut each = Vec::new();
    for b in &files {
        let t = Instant::now();
        let img = crate::ui::art::decode(b, 150).context("decode")?;
        each.push((
            t.elapsed().as_secs_f64() * 1000.0,
            b.len(),
            b.starts_with(&[0xFF, 0xD8]),
            img.size,
        ));
        px += img.pixels.len();
    }
    each.sort_by(|a, b| b.0.total_cmp(&a.0));
    for e in each.iter().take(5) {
        println!(
            "  slowest {:.2} ms, {} KB, jpeg {}, out {:?}",
            e.0,
            e.1 / 1024,
            e.2,
            e.3
        );
    }
    let decode = t.elapsed();
    println!(
        "{} covers: read {:.1} ms, decode+resize to 150 px {:.1} ms ({:.2} ms each, {px} px)",
        files.len(),
        read.as_secs_f64() * 1000.0,
        decode.as_secs_f64() * 1000.0,
        decode.as_secs_f64() * 1000.0 / files.len() as f64
    );
    Ok(())
}

/// Times the cached-thumbnail path: what every launch after the first pays per cover.
fn thumbs() -> Result<()> {
    let mut files: Vec<Vec<u8>> = std::fs::read_dir(paths::thumbs())?
        .flatten()
        .filter_map(|e| std::fs::read(e.path()).ok())
        .collect();
    files.truncate(200);
    let t = Instant::now();
    for f in &files {
        let (_, px) = qoi::decode_to_vec(f).map_err(|e| anyhow::anyhow!("{e}"))?;
        std::hint::black_box(px);
    }
    let d = t.elapsed();
    println!(
        "{} cached thumbnails decoded in {:.1} ms ({:.3} ms each)",
        files.len(),
        d.as_secs_f64() * 1000.0,
        d.as_secs_f64() * 1000.0 / files.len().max(1) as f64
    );
    Ok(())
}

/// Splits library loading into its parts, run 20 times each so the page cache is warm.
fn library() -> Result<()> {
    let time = |label: &str, f: &mut dyn FnMut()| {
        let t = Instant::now();
        for _ in 0..20 {
            f();
        }
        println!(
            "{label:24} {:7.2} ms",
            t.elapsed().as_secs_f64() * 1000.0 / 20.0
        );
    };
    let steam = crate::local::SteamInstall::discover().context("no steam")?;
    let id = steam.users().first().map(|u| u.steam_id).unwrap_or(0);
    time("SteamInstall::discover", &mut || {
        std::hint::black_box(crate::local::SteamInstall::discover());
    });
    time("installed_apps", &mut || {
        std::hint::black_box(steam.installed_apps());
    });
    time("users", &mut || {
        std::hint::black_box(steam.users());
    });
    time("play_stats", &mut || {
        std::hint::black_box(steam.play_stats(id));
    });
    time("Cache::load", &mut || {
        std::hint::black_box(crate::library::Cache::load());
    });
    let cache = crate::library::Cache::load();
    time("library::build", &mut || {
        std::hint::black_box(crate::library::build(Some(&steam), &cache, None));
    });
    Ok(())
}

/// Times going online: server list, connection, and one product-info round trip for the library.
async fn connect() -> Result<()> {
    let t = Instant::now();
    let servers = crate::net::servers().await?;
    let list = t.elapsed();
    let conn = crate::net::handshake(&servers).await?.anonymous().await?;
    let connected = t.elapsed();
    let steam = crate::local::SteamInstall::discover().context("no steam")?;
    let ids: Vec<u32> = steam.installed_apps().iter().map(|a| a.appid).collect();
    let rt = Instant::now();
    crate::net::pics::apps(&conn, &ids[..1], &HashMap::new()).await?;
    let one = rt.elapsed();
    let rt = Instant::now();
    crate::net::pics::apps(&conn, &ids, &HashMap::new()).await?;
    println!(
        "server list {:.0} ms, connected {:.0} ms, one PICS round trip {:.0} ms, {} apps {:.0} ms",
        list.as_secs_f64() * 1000.0,
        connected.as_secs_f64() * 1000.0,
        one.as_secs_f64() * 1000.0,
        ids.len(),
        rt.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}

/// Decodes a `.lzma` file with the bundled liblzma, to compare against the system `xz -d`.
fn lzma(path: &str, size: Option<usize>) -> Result<()> {
    let data = std::fs::read(path)?;
    let size = size.unwrap_or(u64::from_le_bytes(data[5..13].try_into()?) as usize);
    let mut vzip = b"VZa\0\0\0\0".to_vec();
    vzip.extend_from_slice(&data[..5]);
    vzip.extend_from_slice(&data[13..]);
    vzip.extend_from_slice(&0u32.to_le_bytes());
    vzip.extend_from_slice(&(size as u32).to_le_bytes());
    vzip.extend_from_slice(b"zv");
    let t = Instant::now();
    let out = depot::decompress(&vzip, size)?;
    println!(
        "{} MB in {:.0} ms: {:.1} MB/s",
        out.len() >> 20,
        t.elapsed().as_secs_f64() * 1000.0,
        mbps(out.len() as u64, t.elapsed())
    );
    Ok(())
}
