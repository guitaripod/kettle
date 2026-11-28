use crate::depot::cdn::Cdn;
use crate::depot::install::{self, Job, Progress};
use crate::library::{self, AppMeta, Cache, Game, OwnedApp};
use crate::local::SteamInstall;
use crate::net::auth::{GuardPrompt, QrLogin, QrPoll, SavedSession};
use crate::net::pics;
use anyhow::{Context, Result, bail};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use steam_vent::{Connection, ConnectionTrait, ServerList};
use steam_vent_proto::steammessages_clientserver_appinfo::{
    CMsgClientPICSProductInfoRequest, CMsgClientPICSProductInfoResponse,
    cmsg_client_picsproduct_info_request::AppInfo as AppRequest,
};
use steam_vent_proto::steammessages_player_steamclient::CPlayer_GetOwnedGames_Request;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tracing::{info, warn};

pub enum Cmd {
    StartQr,
    CancelQr,
    PasswordLogin {
        account: String,
        password: String,
    },
    Logout,
    Refresh,
    SessionChanged,
    Install {
        appid: u32,
        library: PathBuf,
        prefer_native: bool,
    },
    CancelDownload(u32),
    Uninstall(u32),
}

pub enum Event {
    Status(String),
    Error(String),
    Qr(String),
    Guard(GuardPrompt),
    SignedIn { account: String, steam_id: u64 },
    SignedOut,
    Library(Vec<Game>),
    Queue(Vec<u32>),
    DownloadStarted { appid: u32, progress: Arc<Progress> },
    DownloadFinished { appid: u32, error: Option<String> },
}

pub struct Handle {
    pub cmd: mpsc::UnboundedSender<Cmd>,
    pub events: std::sync::mpsc::Receiver<Event>,
}

type Waker = Arc<dyn Fn() + Send + Sync>;

/// Starts the service on its own small runtime so the UI thread never blocks on the network.
pub fn spawn(waker: Waker) -> Handle {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = std::sync::mpsc::channel();
    let self_tx = cmd_tx.clone();
    std::thread::Builder::new()
        .name("kettle-net".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(Service::new(ev_tx, waker, self_tx).run(cmd_rx));
        })
        .expect("spawn network thread");
    Handle {
        cmd: cmd_tx,
        events: ev_rx,
    }
}

struct Service {
    events: std::sync::mpsc::Sender<Event>,
    waker: Waker,
    self_tx: mpsc::UnboundedSender<Cmd>,
    servers: Option<ServerList>,
    conn: Option<Connection>,
    session: Option<SavedSession>,
    cache: Cache,
    queue: VecDeque<(u32, PathBuf, bool)>,
    active: Option<(u32, Arc<Progress>)>,
    qr: Option<tokio::task::JoinHandle<()>>,
    done_tx: mpsc::UnboundedSender<(u32, Result<()>)>,
    done_rx: Option<mpsc::UnboundedReceiver<(u32, Result<()>)>>,
}

impl Service {
    fn new(
        events: std::sync::mpsc::Sender<Event>,
        waker: Waker,
        self_tx: mpsc::UnboundedSender<Cmd>,
    ) -> Self {
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        Self {
            events,
            waker,
            self_tx,
            servers: None,
            conn: None,
            session: SavedSession::load(),
            cache: Cache::load(),
            queue: VecDeque::new(),
            active: None,
            qr: None,
            done_tx,
            done_rx: Some(done_rx),
        }
    }

    fn emit(&self, ev: Event) {
        let _ = self.events.send(ev);
        (self.waker)();
    }

    fn error(&self, e: impl std::fmt::Display) {
        warn!("{e}");
        self.emit(Event::Error(e.to_string()));
    }

    async fn run(mut self, mut cmds: mpsc::UnboundedReceiver<Cmd>) {
        let mut done_rx = self.done_rx.take().expect("done receiver");
        if let Err(e) = self.connect().await {
            self.error(format!("Offline: {e:#}"));
        }
        self.refresh().await;
        loop {
            tokio::select! {
                Some(cmd) = cmds.recv() => self.handle(cmd).await,
                Some((appid, result)) = done_rx.recv() => self.finish_download(appid, result).await,
                else => break,
            }
        }
    }

    async fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::StartQr => self.start_qr(),
            Cmd::CancelQr => {
                if let Some(t) = self.qr.take() {
                    t.abort();
                }
            }
            Cmd::PasswordLogin { account, password } => self.password_login(account, password),
            Cmd::Logout => {
                SavedSession::forget();
                self.session = None;
                self.cache.owned.clear();
                self.cache.save();
                self.conn = None;
                self.emit(Event::SignedOut);
                let _ = self.connect().await;
                self.refresh().await;
            }
            Cmd::Refresh => self.refresh().await,
            Cmd::SessionChanged => {
                self.session = SavedSession::load();
                self.conn = None;
                if let Err(e) = self.connect().await {
                    self.error(format!("Sign-in failed: {e:#}"));
                }
                self.refresh().await;
            }
            Cmd::Install {
                appid,
                library,
                prefer_native,
            } => {
                if self.active.as_ref().is_some_and(|(a, _)| *a == appid)
                    || self.queue.iter().any(|(a, _, _)| *a == appid)
                {
                    return;
                }
                self.queue.push_back((appid, library, prefer_native));
                self.publish_queue();
                self.pump().await;
            }
            Cmd::CancelDownload(appid) => {
                if let Some((a, p)) = &self.active
                    && *a == appid
                {
                    p.cancel.store(true, Ordering::Relaxed);
                }
                self.queue.retain(|(a, _, _)| *a != appid);
                self.publish_queue();
            }
            Cmd::Uninstall(appid) => {
                if let Err(e) = uninstall(appid) {
                    self.error(format!("Uninstall failed: {e:#}"));
                }
                self.publish_library();
            }
        }
    }

    fn publish_queue(&self) {
        self.emit(Event::Queue(
            self.queue.iter().map(|(a, _, _)| *a).collect(),
        ));
    }

    fn publish_library(&self) {
        let steam = SteamInstall::discover();
        let games = library::build(
            steam.as_ref(),
            &self.cache,
            self.session.as_ref().map(|s| s.steam_id),
        );
        self.emit(Event::Library(games));
    }

    async fn servers(&mut self) -> Result<ServerList> {
        if let Some(s) = &self.servers {
            return Ok(s.clone());
        }
        let s = crate::net::servers().await?;
        self.servers = Some(s.clone());
        Ok(s)
    }

    async fn connect(&mut self) -> Result<()> {
        let servers = self.servers().await?;
        if let Some(session) = self.session.clone() {
            match session.connect(&servers).await {
                Ok(conn) => {
                    self.conn = Some(conn);
                    let name = SteamInstall::discover()
                        .and_then(|s| {
                            s.users()
                                .into_iter()
                                .find(|u| u.steam_id == session.steam_id)
                        })
                        .map(|u| u.persona_name)
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| session.account.clone());
                    self.emit(Event::SignedIn {
                        account: name,
                        steam_id: session.steam_id,
                    });
                    return Ok(());
                }
                Err(e) => {
                    self.error(format!("{e:#}"));
                }
            }
        }
        self.conn = Some(crate::net::handshake(&servers).await?.anonymous().await?);
        Ok(())
    }

    async fn conn(&mut self) -> Result<Connection> {
        if let Some(c) = &self.conn {
            return Ok(c.clone());
        }
        self.connect().await?;
        self.conn.clone().context("not connected")
    }

    fn signed_in(&self) -> bool {
        self.session.is_some() && self.conn.is_some()
    }

    async fn refresh(&mut self) {
        self.publish_library();
        let result = self.refresh_inner().await;
        if let Err(e) = result {
            self.conn = None;
            if self.connect().await.is_ok() {
                if let Err(e) = self.refresh_inner().await {
                    self.error(format!("Refresh failed: {e:#}"));
                }
            } else {
                self.error(format!("Refresh failed: {e:#}"));
            }
        }
        self.publish_library();
        self.emit(Event::Status(String::new()));
    }

    async fn refresh_inner(&mut self) -> Result<()> {
        let conn = self.conn().await?;
        if self.signed_in() {
            self.emit(Event::Status("Loading your library".into()));
            let req = CPlayer_GetOwnedGames_Request {
                steamid: Some(u64::from(conn.steam_id())),
                include_appinfo: Some(true),
                include_played_free_games: Some(true),
                include_free_sub: Some(true),
                ..Default::default()
            };
            let res = conn.service_method(req).await?;
            self.cache.owned = res
                .games
                .iter()
                .map(|g| OwnedApp {
                    appid: g.appid() as u32,
                    name: g.name().to_string(),
                    playtime_minutes: g.playtime_forever().max(0) as u64,
                    last_played: g.rtime_last_played() as u64,
                })
                .collect();
            self.publish_library();
        }
        let steam = SteamInstall::discover();
        let mut wanted: Vec<u32> = self.cache.owned.iter().map(|o| o.appid).collect();
        if let Some(s) = &steam {
            wanted.extend(s.installed_apps().iter().map(|a| a.appid));
        }
        wanted.sort_unstable();
        wanted.dedup();
        self.emit(Event::Status("Checking for updates".into()));
        let changes = change_numbers(&conn, &wanted).await?;
        let stale: Vec<u32> = wanted
            .iter()
            .copied()
            .filter(|id| match (self.cache.meta.get(id), changes.get(id)) {
                (Some(m), Some(&c)) => m.change_number != c,
                (None, _) => true,
                (Some(_), None) => false,
            })
            .collect();
        if !stale.is_empty() {
            info!(count = stale.len(), "fetching product info");
            self.emit(Event::Status(format!(
                "Fetching details for {} apps",
                stale.len()
            )));
            let tokens = if self.signed_in() {
                pics::app_tokens(&conn, &stale).await.unwrap_or_default()
            } else {
                HashMap::new()
            };
            for chunk in stale.chunks(200) {
                for app in pics::apps(&conn, chunk, &tokens).await? {
                    self.cache.meta.insert(
                        app.appid,
                        AppMeta::from_pics(app.appid, app.change_number, &app.kv),
                    );
                }
                self.publish_library();
            }
        }
        self.cache.save();
        Ok(())
    }

    fn start_qr(&mut self) {
        if let Some(t) = self.qr.take() {
            t.abort();
        }
        let events = self.events.clone();
        let waker = self.waker.clone();
        let tx = self.self_tx.clone();
        self.qr = Some(tokio::spawn(async move {
            let emit = |ev| {
                let _ = events.send(ev);
                waker();
            };
            let mut qr = match QrLogin::begin().await {
                Ok(q) => q,
                Err(e) => return emit(Event::Error(format!("QR sign-in unavailable: {e:#}"))),
            };
            emit(Event::Qr(qr.challenge_url.clone()));
            loop {
                tokio::time::sleep(qr.interval()).await;
                match qr.poll().await {
                    Ok(QrPoll::Waiting) => {}
                    Ok(QrPoll::NewChallenge) => emit(Event::Qr(qr.challenge_url.clone())),
                    Ok(QrPoll::Done(session)) => {
                        if let Err(e) = session.save() {
                            emit(Event::Error(format!("Could not save session: {e:#}")));
                        }
                        let _ = tx.send(Cmd::SessionChanged);
                        emit(Event::Status("Signed in".into()));
                        return;
                    }
                    Err(e) => {
                        emit(Event::Error(format!("QR sign-in failed: {e:#}")));
                        return;
                    }
                }
            }
        }));
    }

    fn password_login(&mut self, account: String, password: String) {
        let events = self.events.clone();
        let waker = self.waker.clone();
        let tx = self.self_tx.clone();
        tokio::spawn(async move {
            let emit = |ev| {
                let _ = events.send(ev);
                waker();
            };
            let (ptx, mut prx) = mpsc::channel::<GuardPrompt>(1);
            let forward = {
                let events = events.clone();
                let waker = waker.clone();
                tokio::spawn(async move {
                    while let Some(p) = prx.recv().await {
                        let _ = events.send(Event::Guard(p));
                        waker();
                    }
                })
            };
            let servers = match crate::net::servers().await {
                Ok(s) => s,
                Err(e) => return emit(Event::Error(format!("{e:#}"))),
            };
            let result = crate::net::auth::password_login(&servers, &account, &password, ptx).await;
            forward.abort();
            match result {
                Ok((_conn, session)) => {
                    if let Err(e) = session.save() {
                        emit(Event::Error(format!("Could not save session: {e:#}")));
                    }
                    let _ = tx.send(Cmd::SessionChanged);
                }
                Err(e) => emit(Event::Error(format!("Sign-in failed: {e:#}"))),
            }
        });
    }

    async fn pump(&mut self) {
        if self.active.is_some() {
            return;
        }
        let Some((appid, library, prefer_native)) = self.queue.pop_front() else {
            return;
        };
        self.publish_queue();
        let progress = Arc::new(Progress::default());
        self.active = Some((appid, progress.clone()));
        self.emit(Event::DownloadStarted {
            appid,
            progress: progress.clone(),
        });
        let conn = match self.conn().await {
            Ok(c) => c,
            Err(e) => {
                let _ = self.done_tx.send((appid, Err(e)));
                return;
            }
        };
        let done = self.done_tx.clone();
        let signed_in = self.signed_in();
        tokio::spawn(async move {
            let result = if signed_in {
                download(&conn, appid, library, prefer_native, progress).await
            } else {
                Err(anyhow::anyhow!("Sign in to download games"))
            };
            let _ = done.send((appid, result));
        });
    }

    async fn finish_download(&mut self, appid: u32, result: Result<()>) {
        self.active = None;
        self.emit(Event::DownloadFinished {
            appid,
            error: result.err().map(|e| format!("{e:#}")),
        });
        self.publish_library();
        self.pump().await;
    }
}

async fn change_numbers(conn: &Connection, appids: &[u32]) -> Result<HashMap<u32, u32>> {
    let mut out = HashMap::new();
    for chunk in appids.chunks(500) {
        let req = CMsgClientPICSProductInfoRequest {
            apps: chunk
                .iter()
                .map(|&a| AppRequest {
                    appid: Some(a),
                    ..Default::default()
                })
                .collect(),
            meta_data_only: Some(true),
            ..Default::default()
        };
        let mut stream =
            std::pin::pin!(conn.job_multi::<_, CMsgClientPICSProductInfoResponse>(req));
        while let Some(res) = stream.next().await {
            for app in res?.apps {
                out.insert(app.appid(), app.change_number());
            }
        }
    }
    Ok(out)
}

async fn download(
    conn: &Connection,
    appid: u32,
    library: PathBuf,
    prefer_native: bool,
    progress: Arc<Progress>,
) -> Result<()> {
    *progress.stage.lock().unwrap() = "Preparing".into();
    let tokens = pics::app_tokens(conn, &[appid]).await.unwrap_or_default();
    let app = pics::apps(conn, &[appid], &tokens)
        .await?
        .into_iter()
        .next()
        .context("Steam returned no product info")?;
    let meta = AppMeta::from_pics(appid, app.change_number, &app.kv);
    let steam = SteamInstall::discover();
    let existing = steam
        .as_ref()
        .and_then(|s| s.installed_apps().into_iter().find(|a| a.appid == appid));
    let library = existing
        .as_ref()
        .map(|e| e.library.clone())
        .unwrap_or(library);
    let branch = existing
        .as_ref()
        .map(|e| e.beta_key.clone())
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "public".into());
    let os = if meta.native_linux() && prefer_native {
        "linux"
    } else {
        "windows"
    };
    let depots = install::pick_depots(&app.kv, os, "english", &branch);
    if depots.is_empty() {
        bail!("no downloadable depots for {os}");
    }
    let job = Job {
        appid,
        name: meta.name.clone(),
        install_dir: existing
            .map(|e| e.install_dir)
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| {
                if meta.install_dir.is_empty() {
                    appid.to_string()
                } else {
                    meta.install_dir.clone()
                }
            }),
        library,
        build_id: meta.build_for(&branch),
        branch,
        depots,
        owner: u64::from(conn.steam_id()),
    };
    let cdn = Cdn::discover(conn).await?;
    install::run(conn, &cdn, &job, progress).await
}

fn uninstall(appid: u32) -> Result<()> {
    let steam = SteamInstall::discover().context("no Steam install")?;
    let app = steam
        .installed_apps()
        .into_iter()
        .find(|a| a.appid == appid)
        .context("not installed")?;
    let dir = app.path();
    if app.install_dir.is_empty()
        || !dir.starts_with(app.library.join("steamapps/common"))
        || dir == app.library.join("steamapps/common")
    {
        bail!("refusing to delete {}", dir.display());
    }
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    std::fs::remove_file(app.manifest_path())?;
    Ok(())
}
