use crate::depot::cdn::Cdn;
use crate::depot::install::{self, Job, Progress, human};
use crate::local::SteamInstall;
use crate::net::{self, pics};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Restores the default SIGPIPE action so piping output into `head` ends quietly instead of panicking.
fn quiet_broken_pipes() {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

pub fn run(args: &[String]) -> Result<()> {
    quiet_broken_pipes();
    let rt = tokio::runtime::Runtime::new()?;
    match args.first().map(String::as_str) {
        Some("installed") => {
            let steam = SteamInstall::discover().context("no Steam install found")?;
            for app in steam.installed_apps() {
                println!(
                    "{}\t{}\t{}\t{}",
                    app.appid,
                    app.state_flags,
                    human(app.size_on_disk),
                    app.name
                );
            }
        }
        Some("pics") => {
            let ids: Vec<u32> = args[1..].iter().filter_map(|s| s.parse().ok()).collect();
            rt.block_on(async {
                let conn = net::connect().await?;
                for app in pics::apps(&conn, &ids, &HashMap::new()).await? {
                    println!("{}", app.kv.to_text(&app.appid.to_string()));
                }
                anyhow::Ok(())
            })?;
        }
        Some("install") => {
            let appid: u32 = args
                .get(1)
                .context("usage: install <appid> [library] [os]")?
                .parse()?;
            let library = args.get(2).map(PathBuf::from);
            let os = args.get(3).cloned().unwrap_or_else(|| "linux".into());
            rt.block_on(install_cmd(appid, library, &os))?;
        }
        Some("launch-cmd") => {
            let appid: u32 = args.get(1).context("usage: launch-cmd <appid>")?.parse()?;
            let steam = SteamInstall::discover().context("no Steam install found")?;
            let games = crate::library::build(Some(&steam), &crate::library::Cache::load(), None);
            let game = games
                .iter()
                .find(|g| g.appid == appid)
                .context("not in library")?;
            let cmd = crate::launch::direct_command(&steam, game)?;
            println!(
                "cwd {}",
                cmd.get_current_dir()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            );
            println!(
                "{} {:?}",
                cmd.get_program().to_string_lossy(),
                cmd.get_args().collect::<Vec<_>>()
            );
        }
        Some("bench") => crate::bench::run(&args[1..])?,
        Some("--version" | "-V") => println!("kettle {}", env!("CARGO_PKG_VERSION")),
        Some("qr") => {
            rt.block_on(async {
                let qr = net::auth::QrLogin::begin().await?;
                println!("{}", qr.challenge_url);
                anyhow::Ok(())
            })?;
        }
        Some(other) => bail!("unknown command {other}"),
        None => bail!("usage: kettle [installed|pics|install]"),
    }
    Ok(())
}

async fn install_cmd(appid: u32, library: Option<PathBuf>, os: &str) -> Result<()> {
    let conn = net::connect().await?;
    let tokens = pics::app_tokens(&conn, &[appid]).await.unwrap_or_default();
    let app = pics::apps(&conn, &[appid], &tokens)
        .await?
        .into_iter()
        .next()
        .context("Steam returned no product info")?;
    let library = match library {
        Some(l) => l,
        None => SteamInstall::discover()
            .context("no Steam install found")?
            .libraries[0]
            .clone(),
    };
    std::fs::create_dir_all(library.join("steamapps/common"))?;
    let depots = install::pick_depots(&app.kv, os, "english", "public");
    if depots.is_empty() {
        bail!("no depots match {os}");
    }
    let job = Job {
        appid,
        name: app.kv.str_at("common/name").unwrap_or_default().to_string(),
        install_dir: app
            .kv
            .str_at("config/installdir")
            .map(str::to_string)
            .unwrap_or_else(|| appid.to_string()),
        library,
        branch: "public".into(),
        build_id: app.kv.u64_at("depots/branches/public/buildid").unwrap_or(0),
        depots,
        owner: u64::from(conn.steam_id()),
    };
    println!("installing {} into {}", job.name, job.root().display());
    let cdn = Cdn::discover(&conn).await?;
    let progress = Arc::new(Progress::default());
    let started = Instant::now();
    let reporter = {
        let progress = progress.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let dl = progress.downloaded.load(Ordering::Relaxed);
                println!(
                    "{} {:5.1}% files {}/{} downloaded {}",
                    progress.stage.lock().unwrap(),
                    progress.fraction() * 100.0,
                    progress.files_done.load(Ordering::Relaxed),
                    progress.files_total.load(Ordering::Relaxed),
                    human(dl),
                );
            }
        })
    };
    let result = install::run(&conn, &cdn, &job, progress.clone()).await;
    reporter.abort();
    result?;
    let secs = started.elapsed().as_secs_f64();
    let dl = progress.downloaded.load(Ordering::Relaxed);
    println!(
        "done in {secs:.1}s, downloaded {} ({}/s), {} files",
        human(dl),
        human((dl as f64 / secs) as u64),
        progress.files_total.load(Ordering::Relaxed)
    );
    Ok(())
}
