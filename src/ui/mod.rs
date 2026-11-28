pub(crate) mod art;
mod theme;
mod views;

use crate::backend::{self, Cmd, Event, Handle};
use crate::depot::install::Progress;
use crate::library::{self, Cache, Game};
use crate::local::SteamInstall;
use crate::net::auth::GuardPrompt;
use crate::settings::{Filter, Settings, Sort};
use art::Art;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// With `KETTLE_TRACE` set, prints a start-up milestone in milliseconds since launch.
pub fn mark(label: &str) {
    if std::env::var_os("KETTLE_TRACE").is_some() {
        let since = crate::STARTED
            .get()
            .map_or(0.0, |s| s.elapsed().as_secs_f64() * 1000.0);
        eprintln!("trace: {label} at {since:.1} ms");
    }
}

pub fn run() -> anyhow::Result<()> {
    mark("main");
    let settings = Settings::load();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("kettle")
            .with_app_id("kettle")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 420.0])
            .with_icon(window_icon()),
        multisampling: 0,
        depth_buffer: 0,
        stencil_buffer: 0,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "kettle",
        options,
        Box::new(move |cc| {
            mark("window and GL ready");
            let app = KettleApp::new(&cc.egui_ctx, settings);
            mark("app built");
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Library,
    Downloads,
}

pub struct DownloadUi {
    pub progress: Arc<Progress>,
    pub sample: (Instant, u64),
    pub speed: f64,
    pub error: Option<String>,
    pub finished: bool,
}

pub struct LoginForm {
    pub open: bool,
    pub account: String,
    pub password: String,
    pub busy: bool,
    pub qr: Option<(String, Vec<bool>, usize)>,
}

#[derive(Default)]
pub struct FrameTrace {
    last: Option<Instant>,
    intervals: Vec<f64>,
    cpu: Vec<f64>,
}

pub struct KettleApp {
    backend: Handle,
    steam: Option<SteamInstall>,
    games: Vec<Game>,
    visible: Vec<usize>,
    dirty: bool,
    view: View,
    settings: Settings,
    search: String,
    focus_search: bool,
    selected: Option<u32>,
    keyboard_moved: bool,
    columns: usize,
    art: Art,
    account: Option<(String, u64)>,
    status: String,
    toasts: Vec<(String, bool, Instant)>,
    login: LoginForm,
    guard: Option<GuardPrompt>,
    guard_code: String,
    downloads: HashMap<u32, DownloadUi>,
    queue: Vec<u32>,
    confirm_uninstall: Option<u32>,
    show_settings: bool,
    traced: u8,
    fitted: bool,
    uploads: usize,
    frame_trace: Option<FrameTrace>,
}

impl KettleApp {
    fn new(ctx: &egui::Context, settings: Settings) -> Self {
        let games = replicate_for_bench(library::build(
            SteamInstall::discover().as_ref(),
            &Cache::load(),
            None,
        ));
        let waker_ctx = ctx.clone();
        let backend = backend::spawn(Arc::new(move || waker_ctx.request_repaint()));
        Self::with_backend(ctx, settings, backend, games)
    }

    fn with_backend(
        ctx: &egui::Context,
        settings: Settings,
        backend: Handle,
        games: Vec<Game>,
    ) -> Self {
        ctx.set_theme(egui::Theme::Dark);
        theme::apply(ctx);
        let steam = SteamInstall::discover();
        let art = Art::new(ctx, steam.as_ref().map(|s| s.root.clone()));
        Self {
            backend,
            steam,
            games,
            visible: Vec::new(),
            dirty: true,
            view: View::Library,
            settings,
            search: String::new(),
            focus_search: false,
            selected: None,
            keyboard_moved: false,
            columns: 1,
            art,
            account: None,
            status: "Connecting".into(),
            toasts: Vec::new(),
            login: LoginForm {
                open: false,
                account: String::new(),
                password: String::new(),
                busy: false,
                qr: None,
            },
            guard: None,
            guard_code: String::new(),
            downloads: HashMap::new(),
            queue: Vec::new(),
            confirm_uninstall: None,
            show_settings: false,
            traced: 0,
            fitted: false,
            uploads: 0,
            frame_trace: (std::env::var("KETTLE_TRACE").as_deref() == Ok("frames"))
                .then(FrameTrace::default),
        }
    }

    fn send(&self, cmd: Cmd) {
        let _ = self.backend.cmd.send(cmd);
    }

    fn toast(&mut self, msg: impl Into<String>, error: bool) {
        self.toasts.push((msg.into(), error, Instant::now()));
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    fn drain_events(&mut self) {
        while let Ok(ev) = self.backend.events.try_recv() {
            match ev {
                Event::Status(s) => self.status = s,
                Event::Error(e) => {
                    self.login.busy = false;
                    self.toast(e, true);
                }
                Event::Qr(url) => self.login.qr = qr_modules(&url).map(|(m, w)| (url, m, w)),
                Event::Guard(p) => {
                    self.guard_code.clear();
                    self.guard = Some(p);
                }
                Event::SignedIn { account, steam_id } => {
                    self.account = Some((account, steam_id));
                    self.login = LoginForm {
                        open: false,
                        account: String::new(),
                        password: String::new(),
                        busy: false,
                        qr: None,
                    };
                    self.guard = None;
                    self.send(Cmd::CancelQr);
                }
                Event::SignedOut => self.account = None,
                Event::Library(games) => {
                    self.games = games;
                    self.steam = SteamInstall::discover();
                    self.dirty = true;
                }
                Event::Queue(q) => self.queue = q,
                Event::DownloadStarted { appid, progress } => {
                    self.downloads.insert(
                        appid,
                        DownloadUi {
                            progress,
                            sample: (Instant::now(), 0),
                            speed: 0.0,
                            error: None,
                            finished: false,
                        },
                    );
                }
                Event::DownloadFinished { appid, error } => {
                    let name = self.name_of(appid);
                    match &error {
                        Some(e) if e.contains("cancelled") => {
                            self.downloads.remove(&appid);
                        }
                        Some(e) => self.toast(format!("{name}: {e}"), true),
                        None => self.toast(format!("{name} is ready to play"), false),
                    }
                    if let Some(d) = self.downloads.get_mut(&appid) {
                        d.finished = true;
                        d.error = error;
                    }
                }
            }
        }
    }

    fn name_of(&self, appid: u32) -> String {
        self.games
            .iter()
            .find(|g| g.appid == appid)
            .map_or_else(|| appid.to_string(), |g| g.name.clone())
    }

    fn game(&self, appid: u32) -> Option<&Game> {
        self.games.iter().find(|g| g.appid == appid)
    }

    fn active_download(&self) -> Option<(u32, &DownloadUi)> {
        self.downloads
            .iter()
            .find(|(_, d)| !d.finished)
            .map(|(a, d)| (*a, d))
    }

    fn update_speeds(&mut self) {
        for d in self.downloads.values_mut().filter(|d| !d.finished) {
            let now = Instant::now();
            let bytes = d.progress.downloaded.load(Ordering::Relaxed);
            let dt = now.duration_since(d.sample.0).as_secs_f64();
            if dt >= 0.5 {
                let rate = (bytes.saturating_sub(d.sample.1)) as f64 / dt;
                d.speed = if d.speed == 0.0 {
                    rate
                } else {
                    d.speed * 0.6 + rate * 0.4
                };
                d.sample = (now, bytes);
            }
        }
    }

    /// Recomputes the filtered, sorted index list only when its inputs change.
    fn refilter(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let needle = self.search.to_lowercase();
        let mut idx: Vec<usize> = self
            .games
            .iter()
            .enumerate()
            .filter(|(_, g)| match self.settings.filter {
                Filter::All => true,
                Filter::Installed => g.installed.is_some(),
                Filter::Updates => g.update_available(),
                Filter::NotInstalled => g.installed.is_none(),
            })
            .filter(|(_, g)| {
                needle.is_empty() || g.search_key.contains(&needle) || needle.parse() == Ok(g.appid)
            })
            .map(|(i, _)| i)
            .collect();
        let games = &self.games;
        match self.settings.sort {
            Sort::Name => {}
            Sort::LastPlayed => idx.sort_by_key(|&i| std::cmp::Reverse(games[i].stats.last_played)),
            Sort::Playtime => {
                idx.sort_by_key(|&i| std::cmp::Reverse(games[i].stats.playtime_minutes))
            }
            Sort::Size => idx.sort_by_key(|&i| {
                std::cmp::Reverse(games[i].installed.as_ref().map_or(0, |a| a.size_on_disk))
            }),
        }
        self.visible = idx;
        if self
            .selected
            .is_none_or(|s| !self.visible.iter().any(|&i| self.games[i].appid == s))
        {
            self.selected = self.visible.first().map(|&i| self.games[i].appid);
        }
    }

    fn install_library(&self) -> Option<std::path::PathBuf> {
        let steam = self.steam.as_ref()?;
        self.settings
            .install_library
            .clone()
            .filter(|l| steam.libraries.contains(l))
            .or_else(|| steam.libraries.first().cloned())
    }

    fn primary_action(&mut self, appid: u32) {
        let Some(game) = self.game(appid).cloned() else {
            return;
        };
        let downloading =
            self.downloads.get(&appid).is_some_and(|d| !d.finished) || self.queue.contains(&appid);
        if downloading {
            return;
        }
        match &game.installed {
            Some(_) if !game.update_available() => self.play(&game),
            _ => self.install(appid),
        }
    }

    fn play(&mut self, game: &Game) {
        let Some(steam) = &self.steam else {
            return self.toast("Steam is not installed", true);
        };
        match crate::launch::launch(steam, game, self.settings.launch_mode) {
            Ok(()) => self.toast(format!("Starting {}", game.name), false),
            Err(e) => self.toast(format!("Could not start {}: {e:#}", game.name), true),
        }
    }

    fn install(&mut self, appid: u32) {
        if self.account.is_none() {
            self.login.open = true;
            self.send(Cmd::StartQr);
            return;
        }
        let Some(library) = self.install_library() else {
            return self.toast("No Steam library folder found", true);
        };
        self.downloads.remove(&appid);
        self.send(Cmd::Install {
            appid,
            library,
            prefer_native: self.settings.prefer_native,
        });
    }

    fn modal_open(&self) -> bool {
        self.login.open
            || self.guard.is_some()
            || self.confirm_uninstall.is_some()
            || self.show_settings
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        if self.modal_open() {
            return;
        }
        let search_id = egui::Id::unique("search");
        let focused = ctx.memory(|m| m.focused());
        if focused.is_some_and(|f| f != search_id) {
            return;
        }
        let typing = ctx.memory(|m| m.has_focus(egui::Id::unique("search")));
        let (left, right, up, down, enter, slash, find) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Slash),
                i.modifiers.command && i.key_pressed(egui::Key::F),
            )
        });
        if (slash && !typing) || find {
            self.focus_search = true;
            self.view = View::Library;
            return;
        }
        if self.view != View::Library || self.visible.is_empty() {
            return;
        }
        let pos = self
            .selected
            .and_then(|s| self.visible.iter().position(|&i| self.games[i].appid == s))
            .unwrap_or(0) as isize;
        let cols = self.columns.max(1) as isize;
        let delta = match (left && !typing, right && !typing, up, down) {
            (true, ..) => -1,
            (_, true, ..) => 1,
            (_, _, true, _) => -cols,
            (.., true) => cols,
            _ => 0,
        };
        if delta != 0 {
            let next = (pos + delta).clamp(0, self.visible.len() as isize - 1) as usize;
            self.selected = Some(self.games[self.visible[next]].appid);
            self.keyboard_moved = true;
        }
        if enter && let Some(s) = self.selected {
            self.primary_action(s);
        }
    }

    fn apply_scale(&mut self, ctx: &egui::Context) {
        let want = if self.settings.ui_scale > 0.0 {
            self.settings.ui_scale
        } else {
            1.0
        };
        if (ctx.zoom_factor() - want).abs() > 0.001 {
            ctx.set_zoom_factor(want);
        }
    }
}

impl KettleApp {
    /// Builds the app around a given library with no network service, for benchmarks.
    pub fn headless(ctx: &egui::Context, games: Vec<Game>, settings: Settings) -> Self {
        let (cmd, _) = tokio::sync::mpsc::unbounded_channel();
        let (_, events) = std::sync::mpsc::channel();
        Self::with_backend(ctx, settings, Handle { cmd, events }, games)
    }

    pub fn tick(&mut self, ctx: &egui::Context) {
        self.fit_small_screen(ctx);
        self.drain_events();
        self.update_speeds();
        self.apply_scale(ctx);
        self.toasts.retain(|(_, error, at)| {
            at.elapsed() < Duration::from_secs(if *error { 9 } else { 4 })
        });
        if self.active_download().is_some() || !self.toasts.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        if self
            .downloads
            .values()
            .any(|d| d.finished && d.error.is_none())
            && self.downloads.len() > 8
        {
            self.downloads
                .retain(|_, d| !d.finished || d.error.is_some());
        }
    }

    pub fn draw(&mut self, ui: &mut egui::Ui) {
        let frame_start = Instant::now();
        let ctx = ui.ctx().clone();
        self.uploads = self.art.begin_frame(&ctx);
        self.handle_keys(&ctx);
        self.refilter();
        views::top_bar(self, ui);
        views::status_bar(self, ui);
        match self.view {
            View::Library => {
                views::details_panel(self, ui);
                views::grid(self, ui);
            }
            View::Downloads => views::downloads(self, ui),
        }
        views::login_modal(self, &ctx);
        views::guard_modal(self, &ctx);
        views::uninstall_modal(self, &ctx);
        views::settings_modal(self, &ctx);
        views::toasts(self, &ctx);
        self.trace_startup();
        if self.frame_trace.is_some() {
            self.trace_frame(frame_start);
        }
    }

    /// With `KETTLE_TRACE=frames`, reports frame pacing and UI CPU time for each burst of animation.
    fn trace_frame(&mut self, started: Instant) {
        let Some(t) = self.frame_trace.as_mut() else {
            return;
        };
        let cpu = started.elapsed().as_secs_f64() * 1000.0;
        if let Some(prev) = t.last
            && started.duration_since(prev) < Duration::from_millis(100)
        {
            let gap = started.duration_since(prev).as_secs_f64() * 1000.0;
            if gap > 30.0 {
                eprintln!(
                    "slow frame: {gap:.1} ms since previous, previous ui cpu {:.2} ms, uploads now {}, pending {}",
                    t.cpu.last().copied().unwrap_or(0.0),
                    self.uploads,
                    self.art.pending()
                );
            }
            t.intervals
                .push(started.duration_since(prev).as_secs_f64() * 1000.0);
            t.cpu.push(cpu);
        }
        t.last = Some(started);
        if t.intervals.len() >= 240 {
            let pct = |v: &mut Vec<f64>, p: f64| {
                v.sort_by(f64::total_cmp);
                v[((v.len() - 1) as f64 * p) as usize]
            };
            let (mut iv, mut cpu) = (std::mem::take(&mut t.intervals), std::mem::take(&mut t.cpu));
            let p50 = pct(&mut iv, 0.5);
            let late = iv.iter().filter(|&&i| i > p50 * 1.5).count();
            eprintln!(
                "frames: {} interval p50 {:.2} p99 {:.2} max {:.2} ms, {late} late; ui cpu p50 {:.2} p99 {:.2} ms",
                iv.len(),
                p50,
                pct(&mut iv, 0.99),
                iv[iv.len() - 1],
                pct(&mut cpu, 0.5),
                pct(&mut cpu, 0.99)
            );
        }
    }

    /// Maximises once on screens the default window would not fit comfortably, like the Deck's.
    fn fit_small_screen(&mut self, ctx: &egui::Context) {
        if self.fitted {
            return;
        }
        let Some(monitor) = ctx.input(|i| i.viewport().monitor_size) else {
            return;
        };
        self.fitted = true;
        if monitor.x < 1600.0 || monitor.y < 950.0 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
        }
    }

    /// With `KETTLE_TRACE` set, prints when the first frame and the first full screen of covers land.
    fn trace_startup(&mut self) {
        if self.traced >= 2 || std::env::var_os("KETTLE_TRACE").is_none() {
            return;
        }
        let since = crate::STARTED
            .get()
            .map_or(0.0, |s| s.elapsed().as_secs_f64() * 1000.0);
        if self.traced == 0 {
            eprintln!("trace: first frame at {since:.1} ms");
            self.traced = 1;
        } else if self.art.pending() == 0 {
            eprintln!("trace: covers on screen at {since:.1} ms");
            self.traced = 2;
        }
    }
}

impl eframe::App for KettleApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.tick(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.settings.save();
        for d in self.downloads.values() {
            d.progress.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// `KETTLE_BENCH_GAMES=n` pads the library to `n` entries by repeating real ones, to profile big libraries.
fn replicate_for_bench(real: Vec<Game>) -> Vec<Game> {
    let Some(n) = std::env::var("KETTLE_BENCH_GAMES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    else {
        return real;
    };
    if real.is_empty() {
        return real;
    }
    let mut games: Vec<Game> = (0..n)
        .map(|i| {
            let mut g = real[i % real.len()].clone();
            if i >= real.len() {
                g.name = format!("{} {}", g.name, i / real.len());
                g.search_key = g.name.to_lowercase();
                g.sort_key = g.search_key.clone();
            }
            g
        })
        .collect();
    games.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
    games
}

fn window_icon() -> egui::IconData {
    let img = image::load_from_memory(include_bytes!("../../assets/kettle-128.png"))
        .map(|i| i.to_rgba8())
        .unwrap_or_default();
    egui::IconData {
        width: img.width(),
        height: img.height(),
        rgba: img.into_raw(),
    }
}

fn qr_modules(url: &str) -> Option<(Vec<bool>, usize)> {
    let code = qrcode::QrCode::new(url.as_bytes()).ok()?;
    let width = code.width();
    let modules = code
        .to_colors()
        .into_iter()
        .map(|c| c == qrcode::Color::Dark)
        .collect();
    Some((modules, width))
}
