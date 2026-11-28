use super::art::Kind;
use super::theme::*;
use super::{KettleApp, View};
use crate::backend::Cmd;
use crate::depot::install::human;
use crate::launch::Mode;
use crate::library::Game;
use crate::settings::{Filter, Sort};
use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Layout, Margin, Rect, RichText, Sense, Stroke,
    StrokeKind, TextEdit, Ui, Vec2, pos2, vec2,
};
use std::sync::atomic::Ordering;

const GAP: f32 = 12.0;
const ASPECT: f32 = 1.5;

enum State {
    Playable,
    Update,
    Downloading(f32),
    Queued,
    Available,
}

fn state(app: &KettleApp, game: &Game) -> State {
    if let Some(d) = app.downloads.get(&game.appid)
        && !d.finished
    {
        return State::Downloading(d.progress.fraction());
    }
    if app.queue.contains(&game.appid) {
        return State::Queued;
    }
    match &game.installed {
        Some(_) if game.update_available() => State::Update,
        Some(_) => State::Playable,
        None => State::Available,
    }
}

pub fn top_bar(app: &mut KettleApp, ui: &mut Ui) {
    egui::Panel::top("top")
        .frame(
            egui::Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(14, 10)),
        )
        .show(ui, |ui| {
            let width = ui.available_width();
            let narrow = width < 1000.0;
            let account = app.account.as_ref().map(|(name, _)| name.clone());
            let mut action = None;
            egui::Sides::new().shrink_left().show(
                ui,
                |ui| {
                    if width >= 760.0 {
                        ui.label(RichText::new("kettle").size(20.0).strong().color(ACCENT));
                        ui.add_space(8.0);
                    }
                    view_tabs(app, ui);
                    ui.add_space(8.0);
                    search_box(app, ui, if narrow { 150.0 } else { 220.0 });
                    if narrow {
                        ui.menu_button("View", |ui| {
                            filter_choices(app, ui);
                            ui.separator();
                            sort_choices(app, ui);
                        });
                    } else {
                        egui::ComboBox::from_id_salt("filter")
                            .selected_text(filter_label(app.settings.filter))
                            .show_ui(ui, |ui| filter_choices(app, ui));
                        egui::ComboBox::from_id_salt("sort")
                            .selected_text(sort_label(app.settings.sort))
                            .show_ui(ui, |ui| sort_choices(app, ui));
                    }
                },
                |ui| action = account_controls(account.as_deref(), ui),
            );
            match action {
                Some(AccountAction::Settings) => app.show_settings = true,
                Some(AccountAction::SignIn) => {
                    app.login.open = true;
                    app.send(Cmd::StartQr);
                }
                Some(AccountAction::Refresh) => app.send(Cmd::Refresh),
                Some(AccountAction::SignOut) => app.send(Cmd::Logout),
                None => {}
            }
        });
}

enum AccountAction {
    Settings,
    SignIn,
    Refresh,
    SignOut,
}

fn view_tabs(app: &mut KettleApp, ui: &mut Ui) {
    for (view, label) in [(View::Library, "Library"), (View::Downloads, "Downloads")] {
        let count = if view == View::Downloads {
            app.queue.len() + usize::from(app.active_download().is_some())
        } else {
            0
        };
        let text = if count > 0 {
            format!("{label} ({count})")
        } else {
            label.to_string()
        };
        let selected = app.view == view;
        let rich = RichText::new(text)
            .size(15.0)
            .color(if selected { TEXT } else { MUTED });
        if ui.add(egui::Button::new(rich).frame(selected)).clicked() {
            app.view = view;
        }
    }
}

fn search_box(app: &mut KettleApp, ui: &mut Ui, width: f32) {
    let search = ui.add(
        TextEdit::singleline(&mut app.search)
            .id(egui::Id::unique("search"))
            .hint_text("Search  /")
            .desired_width(width),
    );
    if app.focus_search {
        search.request_focus();
        app.focus_search = false;
    }
    if search.changed() {
        app.dirty = true;
        app.view = View::Library;
    }
    if search.lost_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Escape))
        && !app.search.is_empty()
    {
        app.search.clear();
        app.dirty = true;
    }
}

fn filter_choices(app: &mut KettleApp, ui: &mut Ui) {
    for f in [
        Filter::All,
        Filter::Installed,
        Filter::Updates,
        Filter::NotInstalled,
    ] {
        if ui
            .selectable_value(&mut app.settings.filter, f, filter_label(f))
            .changed()
        {
            app.dirty = true;
            app.settings.save();
        }
    }
}

fn sort_choices(app: &mut KettleApp, ui: &mut Ui) {
    for s in [Sort::Name, Sort::LastPlayed, Sort::Playtime, Sort::Size] {
        if ui
            .selectable_value(&mut app.settings.sort, s, sort_label(s))
            .changed()
        {
            app.dirty = true;
            app.settings.save();
        }
    }
}

fn account_controls(account: Option<&str>, ui: &mut Ui) -> Option<AccountAction> {
    let mut action = None;
    if ui.button("Settings").clicked() {
        action = Some(AccountAction::Settings);
    }
    match account {
        Some(name) => {
            ui.menu_button(RichText::new(name).color(TEXT), |ui| {
                if ui.button("Refresh library").clicked() {
                    action = Some(AccountAction::Refresh);
                    ui.close();
                }
                if ui.button("Sign out").clicked() {
                    action = Some(AccountAction::SignOut);
                    ui.close();
                }
            });
        }
        None => {
            if ui.button(RichText::new("Sign in").color(ACCENT)).clicked() {
                action = Some(AccountAction::SignIn);
            }
        }
    }
    action
}

fn filter_label(f: Filter) -> &'static str {
    match f {
        Filter::All => "All games",
        Filter::Installed => "Installed",
        Filter::Updates => "Updates",
        Filter::NotInstalled => "Not installed",
    }
}

fn sort_label(s: Sort) -> &'static str {
    match s {
        Sort::Name => "Name",
        Sort::LastPlayed => "Recent",
        Sort::Playtime => "Playtime",
        Sort::Size => "Size",
    }
}

pub fn status_bar(app: &mut KettleApp, ui: &mut Ui) {
    egui::Panel::bottom("status")
        .frame(
            egui::Frame::new()
                .fill(BG)
                .inner_margin(Margin::symmetric(14, 5)),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let installed = app.games.iter().filter(|g| g.installed.is_some()).count();
                ui.label(
                    RichText::new(format!("{} games · {installed} installed", app.games.len()))
                        .small()
                        .color(MUTED),
                );
                if !app.status.is_empty() {
                    ui.add(egui::Spinner::new().size(12.0));
                    ui.label(RichText::new(&app.status).small().color(MUTED));
                }
                if let Some((appid, d)) = app.active_download() {
                    let name = app.name_of(appid);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{name} · {:.0}% · {}/s",
                                d.progress.fraction() * 100.0,
                                human(d.speed as u64)
                            ))
                            .small()
                            .color(ACCENT),
                        );
                    });
                }
            });
        });
}

pub fn grid(app: &mut KettleApp, ui: &mut Ui) {
    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(BG).inner_margin(Margin {
            left: 14,
            right: 6,
            top: 6,
            bottom: 0,
        }))
        .show(ui, |ui| {
            if app.visible.is_empty() {
                ui.centered_and_justified(|ui| {
                    let msg = if app.games.is_empty() {
                        "No games yet. Sign in to see your library."
                    } else {
                        "Nothing matches."
                    };
                    ui.label(RichText::new(msg).color(MUTED).size(16.0));
                });
                return;
            }
            let avail = ui.available_width() - 10.0;
            let base = app.settings.cover_width;
            let cols = ((avail + GAP) / (base + GAP)).floor().max(1.0) as usize;
            let card_w = ((avail - GAP * (cols as f32 - 1.0)) / cols as f32).floor();
            let card_h = (card_w * ASPECT).floor();
            let row_h = card_h + GAP + 4.0;
            app.columns = cols;
            let rows = app.visible.len().div_ceil(cols);
            let ppp = ui.ctx().pixels_per_point();
            let tex_w = ((card_w * ppp) as u32).clamp(120, 600);
            let selected_row = app
                .selected
                .and_then(|s| app.visible.iter().position(|&i| app.games[i].appid == s))
                .map(|p| p / cols);
            let scroll_to = app.keyboard_moved.then_some(selected_row).flatten();
            app.keyboard_moved = false;
            let mut area = egui::ScrollArea::vertical().auto_shrink([false; 2]);
            if let Some(row) = scroll_to {
                let offset = ui
                    .ctx()
                    .data(|d| d.get_temp::<f32>(egui::Id::unique("grid_offset")))
                    .unwrap_or(0.0);
                let view_h = ui.available_height();
                let top = row as f32 * row_h;
                if top < offset {
                    area = area.vertical_scroll_offset(top);
                } else if top + row_h > offset + view_h {
                    area = area.vertical_scroll_offset(top + row_h - view_h);
                }
            }
            let out = area.show_rows(ui, row_h, rows, |ui, range| {
                for row in range {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = GAP;
                        for col in 0..cols {
                            let Some(&idx) = app.visible.get(row * cols + col) else {
                                break;
                            };
                            card(app, ui, idx, vec2(card_w, card_h), tex_w);
                        }
                    });
                    ui.add_space(GAP - ui.spacing().item_spacing.y + 4.0);
                }
            });
            ui.ctx().data_mut(|d| {
                d.insert_temp(
                    egui::Id::unique("grid_offset"),
                    out.state.clamped_offset().y,
                )
            });
        });
}

fn card(app: &mut KettleApp, ui: &mut Ui, idx: usize, size: Vec2, tex_w: u32) {
    let game = &app.games[idx];
    let appid = game.appid;
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let st = state(app, game);
    let selected = app.selected == Some(appid);
    let installed = game.installed.is_some();
    let (capsule, name) = (
        game.meta
            .as_ref()
            .map(|m| m.capsule.clone())
            .unwrap_or_else(|| "library_600x900.jpg".into()),
        game.name.clone(),
    );
    let header = game
        .meta
        .as_ref()
        .map(|m| m.header.clone())
        .unwrap_or_else(|| "header.jpg".into());
    let tex = app
        .art
        .get(appid, Kind::Capsule, &capsule, Some(&header), tex_w);
    let painter = ui.painter_at(rect.expand(3.0));
    let radius = CornerRadius::same(6);
    painter.rect_filled(rect, radius, CARD);
    match &tex {
        Some(t) => {
            let img_size = t.size_vec2();
            let target = if img_size.y < img_size.x {
                let h = rect.width() * img_size.y / img_size.x;
                Rect::from_center_size(rect.center(), vec2(rect.width(), h))
            } else {
                rect
            };
            if img_size.y < img_size.x {
                draw_title(&painter, rect.shrink(8.0), &name, Align2::CENTER_TOP);
            }
            let tint = if installed {
                Color32::WHITE
            } else {
                Color32::from_gray(150)
            };
            egui::Image::new(t)
                .corner_radius(radius)
                .tint(tint)
                .paint_at(ui, target);
        }
        None => draw_title(&painter, rect.shrink(10.0), &name, Align2::CENTER_CENTER),
    }
    let hovered = resp.hovered();
    if selected || hovered {
        let color = if selected { ACCENT } else { RAISED };
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(if selected { 2.5 } else { 1.5 }, color),
            StrokeKind::Outside,
        );
    }
    match st {
        State::Downloading(f) => {
            let bar =
                Rect::from_min_max(pos2(rect.left(), rect.bottom() - 6.0), rect.right_bottom());
            painter.rect_filled(bar, CornerRadius::ZERO, Color32::from_black_alpha(200));
            let fill = Rect::from_min_max(
                bar.min,
                pos2(bar.left() + bar.width() * f.clamp(0.0, 1.0), bar.bottom()),
            );
            painter.rect_filled(fill, CornerRadius::ZERO, ACCENT);
        }
        State::Queued => badge(&painter, rect, "QUEUED", MUTED),
        State::Update => badge(&painter, rect, "UPDATE", BLUE),
        State::Playable | State::Available => {}
    }
    if resp.clicked() {
        app.selected = Some(appid);
    }
    if resp.double_clicked() {
        app.primary_action(appid);
    }
    resp.on_hover_text(name);
}

fn draw_title(painter: &egui::Painter, rect: Rect, name: &str, align: Align2) {
    let galley = painter.layout(
        name.to_string(),
        FontId::proportional(14.0),
        TEXT,
        rect.width(),
    );
    let pos = align.align_size_within_rect(galley.size(), rect).min;
    painter.galley(pos, galley, TEXT);
}

fn badge(painter: &egui::Painter, rect: Rect, text: &str, color: Color32) {
    let galley =
        painter.layout_no_wrap(text.to_string(), FontId::proportional(10.5), Color32::BLACK);
    let size = galley.size() + vec2(10.0, 4.0);
    let r = Rect::from_min_size(pos2(rect.right() - size.x - 6.0, rect.top() + 6.0), size);
    painter.rect_filled(r, CornerRadius::same(4), color);
    painter.galley(r.min + vec2(5.0, 2.0), galley, Color32::BLACK);
}

pub fn details_panel(app: &mut KettleApp, ui: &mut Ui) {
    let Some(appid) = app.selected else { return };
    let Some(game) = app.game(appid).cloned() else {
        return;
    };
    egui::Panel::right("details")
        .resizable(true)
        .default_size(380.0)
        .size_range(300.0..=560.0)
        .frame(egui::Frame::new().fill(PANEL).inner_margin(Margin::ZERO))
        .show(ui, |ui| {
            let width = ui.available_width();
            let hero_h = (width / 3.1).round();
            let (hero_rect, _) = ui.allocate_exact_size(vec2(width, hero_h), Sense::hover());
            let ppp = ui.ctx().pixels_per_point();
            let meta = game.meta.clone().unwrap_or_default();
            let hero_asset = if meta.hero.is_empty() {
                "library_hero.jpg".to_string()
            } else {
                meta.hero.clone()
            };
            if let Some(t) = app.art.get(
                appid,
                Kind::Hero,
                &hero_asset,
                Some(&meta.header),
                ((width * ppp) as u32).clamp(300, 1400),
            ) {
                let s = t.size_vec2();
                let crop_h = (s.x / 3.1 / s.y).min(1.0);
                egui::Image::new(&t)
                    .uv(Rect::from_min_max(
                        pos2(0.0, (1.0 - crop_h) / 2.0),
                        pos2(1.0, (1.0 + crop_h) / 2.0),
                    ))
                    .paint_at(ui, hero_rect);
            } else {
                ui.painter()
                    .rect_filled(hero_rect, CornerRadius::ZERO, CARD);
            }
            let fade = Rect::from_min_max(
                pos2(hero_rect.left(), hero_rect.bottom() - 40.0),
                hero_rect.max,
            );
            gradient(ui.painter(), fade, Color32::TRANSPARENT, PANEL);
            let logo_asset = if meta.logo.is_empty() {
                "logo.png".to_string()
            } else {
                meta.logo.clone()
            };
            if let Some(t) = app.art.get(
                appid,
                Kind::Logo,
                &logo_asset,
                None,
                ((width * 0.6 * ppp) as u32).clamp(200, 800),
            ) {
                let s = t.size_vec2();
                let max = vec2(width * 0.6, hero_h * 0.6);
                let scale = (max.x / s.x).min(max.y / s.y);
                let size = s * scale;
                let r = Rect::from_min_size(
                    pos2(hero_rect.left() + 14.0, hero_rect.bottom() - size.y - 10.0),
                    size,
                );
                egui::Image::new(&t).paint_at(ui, r);
            }
            egui::Frame::new()
                .inner_margin(Margin::symmetric(16, 10))
                .show(ui, |ui| {
                    if app.art.is_missing(appid, Kind::Logo) || meta.name.is_empty() {
                        ui.label(RichText::new(&game.name).heading().strong());
                    } else {
                        ui.label(RichText::new(&game.name).size(18.0).strong());
                    }
                    ui.add_space(6.0);
                    action_row(app, ui, &game);
                    ui.add_space(10.0);
                    facts(app, ui, &game);
                });
        });
}

fn gradient(painter: &egui::Painter, rect: Rect, top: Color32, bottom: Color32) {
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 3, 2);
    painter.add(mesh);
}

fn big_button(ui: &mut Ui, text: &str, fill: Color32) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(text)
                .size(17.0)
                .strong()
                .color(Color32::BLACK),
        )
        .fill(fill)
        .min_size(vec2(150.0, 40.0)),
    )
}

fn action_row(app: &mut KettleApp, ui: &mut Ui, game: &Game) {
    let appid = game.appid;
    ui.horizontal(|ui| match state(app, game) {
        State::Playable => {
            if big_button(ui, "Play", GOOD).clicked() {
                app.primary_action(appid);
            }
        }
        State::Update => {
            if big_button(ui, "Update", BLUE).clicked() {
                app.install(appid);
            }
            if ui.button("Play anyway").clicked() {
                app.play(game);
            }
        }
        State::Available => {
            let label = if app.account.is_some() {
                "Install"
            } else {
                "Sign in to install"
            };
            if big_button(ui, label, ACCENT).clicked() {
                app.install(appid);
            }
        }
        State::Downloading(f) => {
            ui.vertical(|ui| {
                let d = app.downloads.get(&appid);
                let stage = d
                    .map(|d| d.progress.stage.lock().unwrap().clone())
                    .unwrap_or_default();
                ui.add(
                    egui::ProgressBar::new(f)
                        .desired_width(ui.available_width() - 90.0)
                        .fill(ACCENT)
                        .text(format!("{:.0}%", f * 100.0)),
                );
                if let Some(d) = d {
                    let left = d
                        .progress
                        .bytes_total
                        .load(Ordering::Relaxed)
                        .saturating_sub(d.progress.bytes_done.load(Ordering::Relaxed));
                    let eta = if d.speed > 1.0 {
                        format_eta(left as f64 / d.speed)
                    } else {
                        String::new()
                    };
                    ui.label(
                        RichText::new(format!("{stage} · {}/s {eta}", human(d.speed as u64)))
                            .small()
                            .color(MUTED),
                    );
                }
                if ui.button("Cancel").clicked() {
                    app.send(Cmd::CancelDownload(appid));
                }
            });
        }
        State::Queued => {
            ui.label(RichText::new("Queued").color(MUTED));
            if ui.button("Remove from queue").clicked() {
                app.send(Cmd::CancelDownload(appid));
            }
        }
    });
}

fn facts(app: &mut KettleApp, ui: &mut Ui, game: &Game) {
    let meta = game.meta.clone().unwrap_or_default();
    let row = |ui: &mut Ui, k: &str, v: String| {
        ui.horizontal(|ui| {
            ui.add_sized(
                [96.0, 18.0],
                egui::Label::new(RichText::new(k).color(MUTED)),
            );
            ui.label(v);
        });
    };
    if game.stats.playtime_minutes > 0 {
        row(ui, "Played", format_playtime(game.stats.playtime_minutes));
    }
    if game.stats.last_played > 0 {
        row(ui, "Last played", format_ago(game.stats.last_played));
    }
    if let Some(i) = &game.installed {
        row(ui, "Size", human(i.size_on_disk));
    }
    if !meta.developer.is_empty() {
        row(ui, "Developer", meta.developer.clone());
    }
    if meta.release > 0 {
        row(ui, "Released", format_date(meta.release));
    }
    let platform = if meta.native_linux() {
        "Native Linux"
    } else if meta.oslist.is_empty() {
        ""
    } else {
        "Proton"
    };
    if !platform.is_empty() {
        row(ui, "Runs on", platform.to_string());
    }
    let deck = match meta.deck {
        3 => Some(("Verified", GOOD)),
        2 => Some(("Playable", ACCENT)),
        1 => Some(("Unsupported", BAD)),
        _ => None,
    };
    if let Some((label, color)) = deck {
        ui.horizontal(|ui| {
            ui.add_sized(
                [96.0, 18.0],
                egui::Label::new(RichText::new("Steam Deck").color(MUTED)),
            );
            ui.label(RichText::new(label).color(color));
        });
    }
    if meta.review > 0 {
        row(ui, "Reviews", format!("{}% positive", meta.review));
    }
    ui.add_space(10.0);
    ui.horizontal_wrapped(|ui| {
        if let Some(i) = &game.installed
            && ui.button("Browse files").clicked()
        {
            open(&i.path().to_string_lossy());
        }
        if ui.button("Store page").clicked() {
            open(&format!(
                "https://store.steampowered.com/app/{}",
                game.appid
            ));
        }
        if game.installed.is_some() {
            if ui
                .button("Verify")
                .on_hover_text("Check every file and repair damaged ones")
                .clicked()
            {
                app.install(game.appid);
            }
            if ui.button(RichText::new("Uninstall").color(BAD)).clicked() {
                app.confirm_uninstall = Some(game.appid);
            }
        }
    });
}

fn open(target: &str) {
    let _ = std::process::Command::new("xdg-open")
        .arg(target)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

pub fn downloads(app: &mut KettleApp, ui: &mut Ui) {
    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(BG).inner_margin(Margin::same(20)))
        .show(ui, |ui| {
            ui.label(RichText::new("Downloads").heading().strong());
            ui.add_space(10.0);
            let mut entries: Vec<(u32, bool)> = app
                .downloads
                .iter()
                .map(|(a, d)| (*a, d.finished))
                .collect();
            entries.sort_by_key(|(_, finished)| *finished);
            let queued = app.queue.clone();
            if entries.is_empty() && queued.is_empty() {
                ui.label(RichText::new("Nothing downloading.").color(MUTED));
                return;
            }
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (appid, finished) in entries {
                    download_row(app, ui, appid, finished);
                }
                for appid in queued {
                    egui::Frame::new()
                        .fill(PANEL)
                        .corner_radius(8)
                        .inner_margin(12)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(app.name_of(appid)).strong());
                                ui.label(RichText::new("Queued").color(MUTED));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.button("Remove").clicked() {
                                        app.send(Cmd::CancelDownload(appid));
                                    }
                                });
                            });
                        });
                    ui.add_space(8.0);
                }
            });
        });
}

fn download_row(app: &mut KettleApp, ui: &mut Ui, appid: u32, finished: bool) {
    let name = app.name_of(appid);
    let Some(d) = app.downloads.get(&appid) else {
        return;
    };
    let p = &d.progress;
    let (done, total) = (
        p.bytes_done.load(Ordering::Relaxed),
        p.bytes_total.load(Ordering::Relaxed),
    );
    let stage = p.stage.lock().unwrap().clone();
    let (speed, error) = (d.speed, d.error.clone());
    let fraction = p.fraction();
    let mut cancel = false;
    let mut retry = false;
    egui::Frame::new()
        .fill(PANEL)
        .corner_radius(8)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(&name).strong().size(15.0));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !finished {
                        cancel = ui.button("Cancel").clicked();
                    } else if error.is_some() {
                        retry = ui.button("Retry").clicked();
                    }
                });
            });
            if let Some(e) = &error {
                ui.label(RichText::new(e).color(BAD));
                return;
            }
            if finished {
                ui.label(RichText::new(format!("Installed · {}", human(total))).color(GOOD));
                return;
            }
            ui.add(
                egui::ProgressBar::new(fraction)
                    .fill(ACCENT)
                    .text(format!("{:.1}%", fraction * 100.0)),
            );
            let eta = if speed > 1.0 {
                format_eta(total.saturating_sub(done) as f64 / speed)
            } else {
                String::new()
            };
            ui.label(
                RichText::new(format!(
                    "{stage} · {} of {} · {}/s {eta}",
                    human(done),
                    human(total),
                    human(speed as u64)
                ))
                .small()
                .color(MUTED),
            );
        });
    ui.add_space(8.0);
    if cancel {
        app.send(Cmd::CancelDownload(appid));
    }
    if retry {
        app.install(appid);
    }
}

fn modal(id: &str) -> egui::Modal {
    egui::Modal::new(egui::Id::unique(id)).frame(
        egui::Frame::new()
            .fill(PANEL)
            .stroke(Stroke::new(1.0, RAISED))
            .corner_radius(12)
            .inner_margin(Margin::same(22)),
    )
}

pub fn login_modal(app: &mut KettleApp, ctx: &egui::Context) {
    if !app.login.open {
        return;
    }
    let resp = modal("login").show(ctx, |ui| {
        ui.set_width(560.0);
        ui.label(RichText::new("Sign in to Steam").heading().strong());
        ui.add_space(10.0);
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(250.0);
                ui.label(RichText::new("Account name").color(MUTED));
                ui.add(TextEdit::singleline(&mut app.login.account).desired_width(240.0));
                ui.label(RichText::new("Password").color(MUTED));
                let pw = ui.add(
                    TextEdit::singleline(&mut app.login.password)
                        .password(true)
                        .desired_width(240.0),
                );
                ui.add_space(8.0);
                let ready = !app.login.account.trim().is_empty()
                    && !app.login.password.is_empty()
                    && !app.login.busy;
                let submit = pw.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui
                    .add_enabled(
                        ready,
                        egui::Button::new("Sign in").min_size(vec2(240.0, 32.0)),
                    )
                    .clicked()
                    || (submit && ready)
                {
                    app.login.busy = true;
                    let account = app.login.account.trim().to_string();
                    let password = std::mem::take(&mut app.login.password);
                    app.send(Cmd::PasswordLogin { account, password });
                }
                if app.login.busy {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new());
                        ui.label(
                            RichText::new("Signing in, approve in the Steam app if asked")
                                .small()
                                .color(MUTED),
                        );
                    });
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new("kettle keeps only Steam's sign-in token, never your password.")
                        .small()
                        .color(MUTED),
                );
            });
            ui.add_sized([12.0, 270.0], egui::Separator::default().vertical());
            ui.vertical_centered(|ui| {
                ui.set_width(270.0);
                ui.label(RichText::new("Or scan with the Steam Mobile App").color(MUTED));
                ui.add_space(6.0);
                match &app.login.qr {
                    Some((_, modules, width)) => draw_qr(ui, modules, *width, 220.0),
                    None => {
                        ui.add_space(90.0);
                        ui.add(egui::Spinner::new().size(24.0));
                        ui.add_space(90.0);
                    }
                }
            });
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    app.login.open = false;
                }
            });
        });
    });
    if resp.should_close() {
        app.login.open = false;
    }
    if !app.login.open {
        app.login.qr = None;
        app.login.password.clear();
        app.send(Cmd::CancelQr);
    }
}

fn draw_qr(ui: &mut Ui, modules: &[bool], width: usize, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(6), Color32::WHITE);
    let quiet = 2.0;
    let cell = size / (width as f32 + quiet * 2.0);
    let origin = rect.min + vec2(cell * quiet, cell * quiet);
    for y in 0..width {
        for x in 0..width {
            if modules[y * width + x] {
                let min = origin + vec2(x as f32 * cell, y as f32 * cell);
                painter.rect_filled(
                    Rect::from_min_size(min, vec2(cell + 0.5, cell + 0.5)),
                    CornerRadius::ZERO,
                    Color32::BLACK,
                );
            }
        }
    }
}

pub fn guard_modal(app: &mut KettleApp, ctx: &egui::Context) {
    let Some(prompt) = &app.guard else { return };
    let message = prompt.message.clone();
    let mut submit = None;
    modal("guard").show(ctx, |ui| {
        ui.set_width(380.0);
        ui.label(RichText::new("Steam Guard").heading().strong());
        let what = if message.starts_with("email") {
            "Enter the code Steam emailed you."
        } else {
            "Enter the code from your Steam Mobile App, or approve the sign-in there."
        };
        ui.label(what);
        ui.add_space(6.0);
        let field = ui.add(
            TextEdit::singleline(&mut app.guard_code)
                .desired_width(200.0)
                .font(FontId::monospace(20.0)),
        );
        field.request_focus();
        ui.horizontal(|ui| {
            if ui.button("Submit").clicked()
                || (field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
            {
                submit = Some(app.guard_code.trim().to_uppercase());
            }
            if ui.button("Cancel").clicked() {
                submit = Some(String::new());
            }
        });
    });
    if let Some(code) = submit {
        if let Some(p) = app.guard.take() {
            let _ = p.reply.try_send(code.clone());
        }
        if code.is_empty() {
            app.login.busy = false;
        }
    }
}

pub fn uninstall_modal(app: &mut KettleApp, ctx: &egui::Context) {
    let Some(appid) = app.confirm_uninstall else {
        return;
    };
    let name = app.name_of(appid);
    let size = app
        .game(appid)
        .and_then(|g| g.installed.as_ref())
        .map(|i| human(i.size_on_disk))
        .unwrap_or_default();
    let mut close = false;
    modal("uninstall").show(ctx, |ui| {
        ui.set_width(380.0);
        ui.label(
            RichText::new(format!("Uninstall {name}?"))
                .heading()
                .strong(),
        );
        ui.label(format!(
            "This deletes its {size} of game files. Saves in the cloud or the Proton prefix stay."
        ));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui
                .add(egui::Button::new(RichText::new("Uninstall").color(Color32::BLACK)).fill(BAD))
                .clicked()
            {
                app.send(Cmd::Uninstall(appid));
                close = true;
            }
            if ui.button("Keep it").clicked() {
                close = true;
            }
        });
    });
    if close {
        app.confirm_uninstall = None;
    }
}

pub fn settings_modal(app: &mut KettleApp, ctx: &egui::Context) {
    if !app.show_settings {
        return;
    }
    let libraries = app
        .steam
        .as_ref()
        .map(|s| s.libraries.clone())
        .unwrap_or_default();
    let resp = modal("settings").show(ctx, |ui| {
        ui.set_width(460.0);
        ui.label(RichText::new("Settings").heading().strong());
        ui.add_space(8.0);
        egui::Grid::new("settings_grid")
            .num_columns(2)
            .spacing([16.0, 10.0])
            .show(ui, |ui| {
                ui.label("Interface scale");
                let mut scale = if app.settings.ui_scale > 0.0 {
                    app.settings.ui_scale
                } else {
                    1.0
                };
                if ui
                    .add(egui::Slider::new(&mut scale, 0.75..=2.0).step_by(0.05))
                    .changed()
                {
                    app.settings.ui_scale = scale;
                }
                ui.end_row();
                ui.label("Cover size");
                ui.add(
                    egui::Slider::new(&mut app.settings.cover_width, 100.0..=260.0).step_by(10.0),
                );
                ui.end_row();
                ui.label("Launch games");
                ui.vertical(|ui| {
                    ui.radio_value(
                        &mut app.settings.launch_mode,
                        Mode::Steam,
                        "Through Steam (overlay, cloud saves)",
                    );
                    ui.radio_value(
                        &mut app.settings.launch_mode,
                        Mode::Direct,
                        "Directly with Proton (no Steam UI)",
                    );
                });
                ui.end_row();
                ui.label("Linux builds");
                ui.checkbox(
                    &mut app.settings.prefer_native,
                    "Prefer native Linux versions",
                );
                ui.end_row();
                ui.label("Install to");
                let current = app
                    .install_library()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "None".into());
                egui::ComboBox::from_id_salt("library")
                    .selected_text(current)
                    .width(260.0)
                    .show_ui(ui, |ui| {
                        for lib in &libraries {
                            let free = crate::local::SteamInstall::free_space(lib)
                                .map(human)
                                .unwrap_or_default();
                            let label = format!("{}  ({free} free)", lib.display());
                            if ui
                                .selectable_label(
                                    app.settings.install_library.as_ref() == Some(lib),
                                    label,
                                )
                                .clicked()
                            {
                                app.settings.install_library = Some(lib.clone());
                            }
                        }
                    });
                ui.end_row();
            });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Done").clicked() {
                    app.show_settings = false;
                }
            });
        });
    });
    if resp.should_close() {
        app.show_settings = false;
    }
    if !app.show_settings {
        app.settings.save();
        app.dirty = true;
    }
}

pub fn toasts(app: &mut KettleApp, ctx: &egui::Context) {
    if app.toasts.is_empty() {
        return;
    }
    egui::Area::new(egui::Id::unique("toasts"))
        .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -40.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            for (msg, error, _) in &app.toasts {
                egui::Frame::new()
                    .fill(if *error {
                        Color32::from_rgb(70, 26, 26)
                    } else {
                        RAISED
                    })
                    .stroke(Stroke::new(1.0, if *error { BAD } else { ACCENT_DIM }))
                    .corner_radius(8)
                    .inner_margin(Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        ui.set_max_width(520.0);
                        ui.label(RichText::new(msg).color(TEXT));
                    });
                ui.add_space(6.0);
            }
        });
}

fn format_playtime(minutes: u64) -> String {
    if minutes < 60 {
        format!("{minutes} min")
    } else {
        format!("{:.1} h", minutes as f64 / 60.0)
    }
}

fn format_eta(secs: f64) -> String {
    let s = secs as u64;
    if s >= 3600 {
        format!("· {}h {}m left", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("· {}m {}s left", s / 60, s % 60)
    } else {
        format!("· {s}s left")
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn format_ago(ts: u64) -> String {
    let days = now().saturating_sub(ts) / 86_400;
    match days {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        2..=30 => format!("{days} days ago"),
        _ => format_date(ts),
    }
}

/// Turns a Unix timestamp into a calendar date (Howard Hinnant's days-to-civil algorithm).
fn format_date(ts: u64) -> String {
    let z = (ts / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!("{day} {} {year}", MONTHS[(month - 1) as usize])
}
