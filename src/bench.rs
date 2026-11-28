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
            let appid: u32 = args.get(1).context("usage: bench fetch <appid> <os> <MB>")?.parse()?;
            let os = args.get(2).map(String::as_str).unwrap_or("linux");
            let mb: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(200);
            tokio::runtime::Runtime::new()?.block_on(fetch(appid, os, mb))
        }
        Some("chunks") => chunks(),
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
        let Ok(key) = crate::depot::cdn::depot_key(&conn, appid, pick.depot).await else { continue };
        let (manifest, raw) = cdn.manifest(&conn, appid, pick.depot, pick.gid, "public", Some(&key)).await?;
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
    for e in std::fs::read_dir(fixture_dir()).context("run `kettle bench fetch` first")?.flatten() {
        let dir = e.path();
        let key: DepotKey = std::fs::read(dir.join("key"))?.try_into().map_err(|_| anyhow::anyhow!("bad key"))?;
        let manifest = Manifest::from_cdn_zip(&std::fs::read(dir.join("manifest.zip"))?, Some(&key))?;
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
    let all: Vec<(&DepotKey, &Chunk, &Vec<u8>)> =
        fixtures.iter().flat_map(|f| f.chunks.iter().map(move |(c, d)| (&f.key, c, d))).collect();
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
        println!("  {codec:5} {n:5} chunks {:8.1} MB/s decompress", mbps(*bytes, d));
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
                    let Some((key, chunk, data)) = all.get(i) else { break };
                    depot::process_chunk(key, data, chunk).expect("process");
                }
            });
        }
    });
    let d = t.elapsed();
    let single: Duration = t_decrypt + t_decompress.values().sum::<Duration>() + t_adler;
    println!("pipeline 1 thread {:8.1} MB/s", mbps(original, single));
    println!("pipeline {threads} threads {:8.1} MB/s ({:.0} ms)", mbps(original, d), d.as_secs_f64() * 1000.0);
    Ok(())
}
