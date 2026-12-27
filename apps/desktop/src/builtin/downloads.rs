//! Downloads: update queue, recently updated games, and download settings.
//! The transfer engine itself (depot downloader) plugs in here next; until
//! then the queue shows what Steam has marked as needing an update.

use client::update_policy::DownloadPolicy;
use egui::{Align, Layout, Rect, Sense, Ui, vec2};
use extensions::{Ctx, Extension, Manifest, PageSpec};
use i18n::t;
use model::{InstallState, art};
use serde::{Deserialize, Serialize};
use ui::{Theme, icons, widgets as w};

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadSettings {
    pub region: String,
    pub limit_bandwidth: bool,
    /// KB/s
    pub limit_kbps: u32,
    pub while_playing: bool,
    pub schedule: bool,
    pub schedule_from: u8,
    pub schedule_to: u8,
    pub show_bits: bool,
    /// Parallel chunk downloads.
    pub connections: u32,
    /// Minutes between checks for new game builds while signed in; 0 is off.
    pub update_check_minutes: u32,
}

/// The update-check intervals Settings offers, in minutes (0 is off).
const UPDATE_CHECK_MINUTES: [u32; 8] = [0, 15, 30, 60, 180, 360, 720, 1440];

fn update_check_label(minutes: u32) -> String {
    match minutes {
        0 => t!("Off").to_string(),
        m if m < 60 => t!("{n} min", n = m).to_string(),
        m => t!("{n} h", n = m / 60).to_string(),
    }
}

impl Default for DownloadSettings {
    fn default() -> Self {
        Self {
            region: "auto".into(),
            limit_bandwidth: false,
            limit_kbps: 10_000,
            while_playing: false,
            schedule: false,
            schedule_from: 1,
            schedule_to: 7,
            show_bits: false,
            connections: 16,
            update_check_minutes: 60,
        }
    }
}

pub struct Downloads {
    flags: super::settings::SharedFlags,
    /// Regions measured from this PC, fastest first.
    regions: Option<Vec<model::DownloadRegion>>,
    probing: bool,
    region_sent: bool,
    settings: DownloadSettings,
    /// Last limits sent to the engine.
    sent: Option<(u64, u32)>,
    sent_update_check: Option<u32>,
    /// Last schedule and per-game choices sent to the engine, which follows them.
    policy: Option<DownloadPolicy>,
    /// Network and disk speed (bytes/s), one sample a second, for the graph.
    history: std::collections::VecDeque<(u64, u64)>,
    last_sample: Option<std::time::Instant>,
    /// Queued game being dragged to a new place.
    dragging: Option<model::AppId>,
    /// Order just sent to the engine, shown until the engine reports it.
    pending_order: Option<Vec<model::AppId>>,
}

/// Seconds of speed history the graph shows.
const HISTORY: usize = 120;

/// Downloads that are still running (not finished or failed).
fn running(state: &client::State) -> impl Iterator<Item = &model::DownloadStatus> {
    state.downloads.values().filter(|d| !matches!(d.phase, model::DownloadPhase::Done | model::DownloadPhase::Failed))
}

impl Downloads {
    pub fn new(flags: super::settings::SharedFlags) -> Self {
        Self { flags, regions: None, probing: false, region_sent: false, settings: Default::default(), sent: None, sent_update_check: None, policy: None, history: Default::default(), last_sample: None, dragging: None, pending_order: None }
    }

    /// Record the current speeds once a second while anything runs; the
    /// graph starts over when downloads stop.
    fn sample(&mut self, ctx: &Ctx) {
        let mut any = false;
        let (mut net, mut disk) = (0u64, 0u64);
        for d in running(ctx.state).filter(|d| !d.paused) {
            any = true;
            net += d.speed;
            disk += d.disk_speed;
        }
        if !any && running(ctx.state).next().is_none() {
            self.history.clear();
            self.last_sample = None;
            return;
        }
        let now = std::time::Instant::now();
        if self.last_sample.is_some_and(|t| now.duration_since(t).as_secs_f32() < 1.0) {
            return;
        }
        self.last_sample = Some(now);
        self.history.push_back((net, disk));
        while self.history.len() > HISTORY {
            self.history.pop_front();
        }
    }
}

impl Extension for Downloads {
    fn manifest(&self) -> Manifest {
        Manifest { id: "downloads", name: "Downloads", author: "Aurora", description: "Download queue and settings", core: true, ..Manifest::DEFAULT }
    }

    fn pages(&self) -> Vec<PageSpec> {
        vec![PageSpec::new("downloads", "Downloads", icons::DOWNLOAD).hidden().order(900)]
    }

    fn on_event(&mut self, event: &client::Event, ctx: &mut Ctx) {
        match event {
            client::Event::LoggedIn { .. } => {
                self.reset_session();
            }
            client::Event::Regions(list) => {
                self.regions = Some(list.clone());
                self.probing = false;
            }
            // The engine pauses it, and carries on when the game closes.
            client::Event::GameStarted { .. } => {
                if running(ctx.state).any(|d| !d.verifying() && !d.paused && self.waits_for_game(ctx.state, d.app_id)) {
                    ctx.toast(t!("Downloads paused while you play"));
                }
            }
            client::Event::Download(_) => self.sample(ctx),
            _ => {}
        }
        self.sync_limits(ctx);
        self.sync_policy(ctx);
    }

    fn tick(&mut self, ctx: &mut Ctx) {
        self.sync_policy(ctx);
    }

    fn page(&mut self, _page: &str, ui: &mut Ui, ctx: &mut Ctx) {
        let t = ctx.theme.clone();
        self.sync_limits(ctx);
        self.sample(ctx);
        if running(ctx.state).next().is_some() {
            // Keep the speed and graph moving while the page is open.
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
        }
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(26.0);
            w::centered(ui, 1100.0, 32.0, |ui| {
                w::page_title(ui, &t, t!("Downloads"), None);
                self.speed_card(ui, &t, ctx);
                ui.add_space(20.0);
                self.active(ui, &t, ctx);

                // Newer builds the manifest's own state doesn't show.
                let updates = ctx.with_ext::<super::library::Library, _>("library", |lib, cx| lib.games_needing_update(cx)).unwrap_or_default();
                // Games already downloading or queued are listed above, not here.
                let busy = |id: model::AppId| running(ctx.state).any(|d| d.app_id == id) || ctx.state.download_queue.contains(&id);
                // Nor those this account's library doesn't have: they can't be updated here.
                let listed = |id: model::AppId| ctx.state.apps.as_ref().is_none_or(|a| a.contains_key(&id));
                let mut queue: Vec<_> = ctx.local.games.iter().filter(|g| (g.state == InstallState::Downloading || (g.state == InstallState::UpdateRequired && listed(g.app_id)) || updates.iter().any(|u| u.0 == g.app_id)) && !busy(g.app_id)).collect();
                queue.sort_by(|a, b| model::cmp_ignore_case(&a.name, &b.name));
                w::section(ui, &t, &t!("Up next ({n})", n = queue.len()), None);
                if queue.is_empty() {
                    w::card(&t).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(w::text(icons::CHECK, 22.0, t.play));
                            ui.vertical(|ui| {
                                ui.label(w::text_semibold(t!("Everything is up to date"), 15.0, t.text));
                                ui.label(w::text(t!("Updates show up here when a game needs one."), 13.0, t.text_dim));
                            });
                        });
                    });
                }
                if queue.len() > 1 {
                    if w::button(ui, &t, Some(icons::DOWNLOAD), t!("Download all"), w::Kind::Primary, w::Size::Sm).clicked() {
                        let refused = queue.iter().map(|g| g.app_id).filter(|id| !ctx.request(&format!("update:{id}"))).collect::<Vec<_>>();
                        if let Some(id) = refused.first() {
                            // No library to ask (turned off): its page does it.
                            ctx.navigate("library", Some(format!("update:{id}")));
                        }
                    }
                    ui.add_space(8.0);
                }
                for g in &queue {
                    let status = if g.state == InstallState::Downloading {
                        t!("Downloading").to_string()
                    } else {
                        self.update_note(ctx.state, g.app_id).unwrap_or_else(|| t!("Update required").to_string())
                    };
                    row(ui, &t, ctx, g.app_id, &g.name, &status, &ui::bytes(g.size_on_disk), true);
                }
                ui.add_space(20.0);

                let mut recent: Vec<_> = ctx.local.games.iter().filter(|g| g.last_updated.is_some()).collect();
                recent.sort_by_key(|g| std::cmp::Reverse(g.last_updated));
                w::section(ui, &t, t!("Recently updated"), None);
                if recent.is_empty() {
                    ui.label(w::text(t!("No games installed on this PC yet."), 13.5, t.text_faint));
                }
                for g in recent.iter().take(12) {
                    let when = g.last_updated.map(ui::ago).unwrap_or_default();
                    let mut detail = t!("Updated {when}", when = when);
                    if let Some(b) = g.last_update_bytes {
                        detail = format!("{detail}  ·  {}", t!("{size} downloaded", size = ui::bytes(b)));
                    }
                    row(ui, &t, ctx, g.app_id, &g.name, &detail, &t!("{size} on disk", size = ui::bytes(g.size_on_disk)), false);
                }
                ui.add_space(40.0);
            });
        });
    }

    fn settings(&mut self, ui: &mut Ui, ctx: &mut Ctx) -> bool {
        let t = ctx.theme.clone();
        self.sync_limits(ctx);
        self.settings_card(ui, &t, ctx);
        true
    }

    fn as_any(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn save(&self) -> Option<String> {
        serde_json::to_string(&self.settings).ok()
    }

    fn load(&mut self, data: &str) {
        self.settings = crate::salvage::json(data);
    }
}

impl Downloads {
    /// The settings, for Big Picture's settings page.
    pub(crate) fn tv_settings(&self) -> DownloadSettings {
        self.settings.clone()
    }

    /// Apply settings changed in Big Picture, like this page would.
    pub(crate) fn tv_apply(&mut self, ctx: &Ctx, s: DownloadSettings) {
        let moved = s.region != self.settings.region;
        self.settings = s;
        self.sync_limits(ctx);
        if moved {
            ctx.send(region_command(&self.settings.region));
        }
    }

    /// Format a transfer speed using the user's bytes/bits preference.
    pub(crate) fn tv_rate(&self, bytes_per_sec: u64) -> String {
        self.rate(bytes_per_sec)
    }

    /// The regions to pick from, fastest first: (id, name). Measures them
    /// the first time.
    pub(crate) fn tv_regions(&mut self, ctx: &Ctx) -> Vec<(String, String)> {
        if self.regions.is_none() && !self.probing {
            self.probing = true;
            ctx.send(client::Command::ProbeRegions);
        }
        self.regions.iter().flatten().map(|r| (if r.cell_id == 0 { format!("host:{}", r.host) } else { r.cell_id.to_string() }, r.name.clone())).collect()
    }

    // Settings sent before sign-in may have been ignored by the login loop.
    fn reset_session(&mut self) {
        self.sent = None;
        self.sent_update_check = None;
        self.region_sent = false;
        self.policy = None;
    }

    /// Tell the engine the schedule and the per-game choices when they change
    /// (here, in a game's Properties or in Big Picture).
    fn sync_policy(&mut self, ctx: &mut Ctx) {
        if ctx.state.phase != client::state::Phase::LoggedIn {
            return;
        }
        let games = ctx.with_ext::<super::library::Library, _>("library", |lib, _| lib.download_choices()).unwrap_or_default();
        let s = &self.settings;
        let want = DownloadPolicy {
            auto_updates: self.flags.lock().unwrap().auto_updates,
            window: s.schedule.then_some((s.schedule_from, s.schedule_to)),
            while_playing: s.while_playing,
            ..games
        };
        if self.policy.as_ref() != Some(&want) {
            ctx.send(client::Command::DownloadPolicy(want.clone()));
            self.policy = Some(want);
        }
    }

    /// Does this download wait until the player closes the game?
    pub(crate) fn waits_for_game(&self, state: &client::State, id: model::AppId) -> bool {
        state.playing.is_some_and(|game| self.policy.as_ref().is_some_and(|p| p.waits_for_game(id, game == id)))
    }

    /// Why an update that is available hasn't been queued by itself.
    pub(crate) fn update_note(&self, state: &client::State, id: model::AppId) -> Option<String> {
        let p = self.policy.as_ref()?;
        if p.on_launch.contains(&id) {
            return Some(t!("Updates when you launch it").to_string());
        }
        match p.window {
            Some((from, _)) if p.auto_updates && state.update_window == Some(false) => {
                Some(t!("Waiting for the update schedule: starts at {time}", time = format!("{from:02}:00")))
            }
            _ => None,
        }
    }

    fn sync_limits(&mut self, ctx: &Ctx) {
        if !self.region_sent && ctx.state.steam_id != 0 {
            self.region_sent = true;
            ctx.send(region_command(&self.settings.region));
        }
        let want = (if self.settings.limit_bandwidth { self.settings.limit_kbps as u64 } else { 0 }, self.settings.connections);
        if self.sent != Some(want) {
            ctx.send(client::Command::DownloadLimits { limit_kbps: want.0, concurrency: want.1 });
            self.sent = Some(want);
        }
        let minutes = self.settings.update_check_minutes;
        if self.sent_update_check != Some(minutes) {
            ctx.send(client::Command::UpdateCheckInterval { minutes });
            self.sent_update_check = Some(minutes);
        }
    }

    fn rate(&self, bytes_per_sec: u64) -> String {
        if self.settings.show_bits {
            format!("{:.1} Mbps", bytes_per_sec as f64 * 8.0 / 1_000_000.0)
        } else {
            format!("{}/s", ui::bytes(bytes_per_sec))
        }
    }

    /// The running download, the queue, and what finished this session.
    fn active(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx) {
        let running: Vec<model::DownloadStatus> = running(ctx.state).cloned().collect();
        if !running.is_empty() || !ctx.state.download_queue.is_empty() {
            w::section(ui, t, t!("Downloading"), None);
        }
        for d in &running {
            let name = ctx.state.app_name(d.app_id).unwrap_or_default().to_string();
            w::card(t).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(184.0, 86.0), Sense::hover());
                    w::image_or_skeleton(ui, t, r, &art::header(d.app_id), t.corner_small());
                    ui.vertical(|ui| {
                        ui.label(w::text_bold(&name, 17.0, t.text));
                        // Downloading / Writing to disk / Checking existing files…
                        ui.label(w::text_semibold(i18n::tr_dyn(d.activity()), 13.5, t.accent));
                        let width = (ui.available_width() - 120.0).max(80.0);
                        // Like Steam: an update shows only its own size (0 / 6 GB),
                        // a verification how much of the game it has checked.
                        let (done, total) = d.shown();
                        w::progress(ui, t, d.fraction(), width);
                        let line = if d.verifying() {
                            format!("{} / {}   ·   {}%", ui::bytes(done), ui::bytes(total), (d.fraction() * 100.0) as u32)
                        } else {
                            let left = d.download_total.saturating_sub(d.downloaded);
                            let eta = if d.speed > 0 && !d.paused { ui::playtime(left / d.speed / 60 + 1) } else { "—".into() };
                            format!(
                                "{} / {}   ·   {}   ·   {}   ·   {}",
                                ui::bytes(done),
                                ui::bytes(total),
                                t!("network {rate}", rate = self.rate(d.speed)),
                                // Disk in MB/s like Steam; network in the unit picked in settings.
                                t!("disk {rate}", rate = format!("{}/s", ui::bytes(d.disk_speed))),
                                t!("{time} left", time = eta)
                            )
                        };
                        ui.label(w::text(line, 12.5, t.text_dim));
                        notes(ui, t, d);
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if w::icon_button(ui, t, ui::icons::X, t!("Cancel"), false, 0).clicked() {
                            ctx.send(if d.verifying() { client::Command::CancelVerify { app_id: d.app_id } } else { client::Command::CancelDownload { app_id: d.app_id } });
                        }
                        if d.verifying() {
                        } else if d.paused {
                            if w::icon_button(ui, t, ui::icons::PLAY, t!("Resume"), false, 0).clicked() {
                                ctx.send(client::Command::ResumeDownload { app_id: d.app_id });
                            }
                        } else if w::icon_button(ui, t, "\u{E39E}", t!("Pause"), false, 0).clicked() {
                            ctx.send(client::Command::PauseDownload { app_id: d.app_id });
                        }
                    });
                });
            });
            ui.add_space(8.0);
        }
        self.queued(ui, t, ctx, &running);
        let finished: Vec<model::DownloadStatus> = ctx.state.downloads.values().filter(|d| matches!(d.phase, model::DownloadPhase::Done | model::DownloadPhase::Failed)).cloned().collect();
        if !finished.is_empty() {
            ui.add_space(12.0);
            w::section(ui, t, t!("Finished this session"), None);
            for d in finished {
                let name = ctx.state.app_name(d.app_id).unwrap_or_default().to_string();
                ui.horizontal(|ui| {
                    let (icon, color) = if d.error.is_some() { (ui::icons::WARNING, t.danger) } else { (ui::icons::CHECK, t.play) };
                    ui.label(w::text(icon, 16.0, color));
                    ui.label(w::text_medium(name, 14.0, t.text));
                    if let Some(e) = &d.error {
                        ui.label(w::text(i18n::tr_dyn(e), 12.5, t.danger));
                    } else {
                        // What came over the network (an update's own size).
                        let size = if d.download_total > 0 { d.download_total } else { d.disk_total };
                        ui.label(w::text(ui::bytes(size), 12.5, t.text_faint));
                    }
                });
                notes(ui, t, &d);
            }
        }
        ui.add_space(20.0);
    }

    /// Queued games, in download order; the one downloading is never listed
    /// twice. Drag a row by its handle, or use the arrows, to reorder.
    fn queued(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx, running: &[model::DownloadStatus]) {
        let engine: Vec<model::AppId> = ctx.state.download_queue.iter().copied().filter(|id| !running.iter().any(|d| d.app_id == *id)).collect();
        // Until the engine reports the order we sent, show that one.
        let queue = match &self.pending_order {
            Some(p) if *p == engine => {
                self.pending_order = None;
                engine
            }
            Some(p) if p.len() == engine.len() && p.iter().all(|id| engine.contains(id)) => p.clone(),
            _ => {
                self.pending_order = None;
                engine
            }
        };
        if self.dragging.is_some_and(|d| !queue.contains(&d)) {
            self.dragging = None;
        }
        let n = queue.len();
        let mut rects = Vec::with_capacity(n);
        let mut moved: Option<Vec<model::AppId>> = None;
        for (i, &id) in queue.iter().enumerate() {
            let name = ctx.state.app_name(id).unwrap_or_default().to_string();
            let dragged = self.dragging == Some(id);
            let row = ui.horizontal(|ui| {
                let handle = ui
                    .add(egui::Label::new(w::text(icons::DOTS, 18.0, if dragged { t.accent } else { t.text_faint })).sense(Sense::drag()))
                    .on_hover_cursor(egui::CursorIcon::Grab)
                    .on_hover_text(t!("Drag to change the order"));
                if handle.drag_started() {
                    self.dragging = Some(id);
                }
                let (r, _) = ui.allocate_exact_size(vec2(92.0, 43.0), Sense::hover());
                w::image_or_skeleton(ui, t, r, &art::header(id), t.corner_small());
                ui.label(w::text_medium(name, 14.0, t.text));
                let waits = self.waits_for_game(ctx.state, id);
                let status = if waits { t!("Waiting until you stop playing").to_string() } else { t!("Queued · #{n}", n = i + 1) };
                ui.label(w::text(status, 12.5, t.text_faint));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if w::icon_button(ui, t, ui::icons::X, t!("Remove from queue"), false, 0).clicked() {
                        ctx.send(client::Command::CancelDownload { app_id: id });
                    }
                    if waits && running.is_empty() && w::icon_button(ui, t, icons::PLAY, t!("Resume"), false, 0).clicked() {
                        ctx.send(client::Command::ResumeDownload { app_id: id });
                    }
                    let mut order = queue.clone();
                    if ui.add_enabled_ui(i + 1 < n, |ui| w::icon_button(ui, t, icons::CARET_DOWN, t!("Move down"), false, 0)).inner.clicked() {
                        order.swap(i, i + 1);
                        moved = Some(order.clone());
                    }
                    if ui.add_enabled_ui(i > 0, |ui| w::icon_button(ui, t, icons::CARET_UP, t!("Move up"), false, 0)).inner.clicked() {
                        order.swap(i, i - 1);
                        moved = Some(order.clone());
                    }
                    if i > 1 && w::icon_button(ui, t, icons::LIGHTNING, t!("Download next"), false, 0).clicked() {
                        order.remove(i);
                        order.insert(0, id);
                        moved = Some(order);
                    }
                });
            });
            let rect = row.response.rect;
            if dragged {
                ui.painter().rect_filled(rect.expand(3.0), t.corner_small(), t.accent.gamma_multiply(0.12));
            }
            rects.push((id, rect));
            ui.add_space(4.0);
        }
        // Dragging: a line shows where the game will land; letting go moves it.
        if let Some(d) = self.dragging {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            let others: Vec<(model::AppId, egui::Rect)> = rects.iter().copied().filter(|(id, _)| *id != d).collect();
            if let Some(pos) = ui.ctx().pointer_latest_pos() {
                let at = others.iter().filter(|(_, r)| r.center().y < pos.y).count();
                if let (Some(first), Some(last)) = (rects.first(), rects.last()) {
                    let y = match others.get(at) {
                        Some((_, r)) => r.top() - 2.0,
                        None => others.last().map(|(_, r)| r.bottom() + 2.0).unwrap_or(last.1.bottom()),
                    };
                    ui.painter().hline(first.1.left()..=first.1.right(), y, egui::Stroke::new(2.0, t.accent));
                }
                if ui.input(|i| i.pointer.any_released()) {
                    let mut order: Vec<model::AppId> = others.iter().map(|(id, _)| *id).collect();
                    order.insert(at.min(order.len()), d);
                    if order != queue {
                        moved = Some(order);
                    }
                    self.dragging = None;
                }
            }
            if !ui.input(|i| i.pointer.any_down()) {
                self.dragging = None;
            }
        }
        if let Some(order) = moved {
            ctx.send(client::Command::ReorderDownloads(order.clone()));
            self.pending_order = Some(order);
        }
    }

    fn speed_card(&self, ui: &mut Ui, t: &Theme, ctx: &Ctx) {
        let total: u64 = ctx.local.games.iter().map(|g| g.size_on_disk).sum();
        let active: Vec<&model::DownloadStatus> = running(ctx.state).collect();
        let speed: u64 = active.iter().filter(|d| !d.paused).map(|d| d.speed).sum();
        let disk: u64 = active.iter().filter(|d| !d.paused).map(|d| d.disk_speed).sum();
        w::card(t).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                w::stat(ui, t, t!("Current speed"), &self.rate(speed));
                ui.add_space(28.0);
                w::stat(ui, t, t!("Disk"), &format!("{}/s", ui::bytes(disk)));
                ui.add_space(28.0);
                w::stat(ui, t, t!("Installed"), &t!("{n} games · {size}", n = ctx.local.games.len(), size = ui::bytes(total)));
                ui.add_space(28.0);
                w::stat(ui, t, t!("Libraries"), &ctx.local.libraries.len().to_string());
            });
            ui.add_space(8.0);
            // Network speed over the last two minutes (disk speed as a fainter line).
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 70.0), Sense::hover());
            let p = ui.painter_at(rect);
            p.rect_filled(rect, t.corner_small(), t.raised);
            for i in 1..4 {
                let y = rect.top() + rect.height() * i as f32 / 4.0;
                p.hline(rect.x_range(), y, egui::Stroke::new(1.0, t.border));
            }
            let message = if active.is_empty() {
                Some(t!("No active downloads").to_string())
            } else if active.iter().all(|d| d.paused) {
                Some(t!("Paused").to_string())
            } else {
                None
            };
            if self.history.len() >= 2 && message.is_none() {
                let peak = self.history.iter().map(|(n, d)| (*n).max(*d)).max().unwrap_or(0).max(1_000_000) as f32;
                let inner = rect.shrink2(vec2(0.0, 6.0));
                let x_of = |i: usize| rect.right() - (self.history.len() - 1 - i) as f32 * rect.width() / (HISTORY - 1) as f32;
                let y_of = |v: u64| inner.bottom() - inner.height() * (v as f32 / peak);
                let line = |pick: fn(&(u64, u64)) -> u64| -> Vec<egui::Pos2> {
                    self.history.iter().enumerate().map(|(i, s)| egui::pos2(x_of(i), y_of(pick(s)))).collect()
                };
                let net = line(|s| s.0);
                // Filled area under the network line, one quad per sample.
                let fill = t.accent.gamma_multiply(0.18);
                for pair in net.windows(2) {
                    let (a, b) = (pair[0], pair[1]);
                    let quad = vec![a, b, egui::pos2(b.x, rect.bottom()), egui::pos2(a.x, rect.bottom())];
                    p.add(egui::Shape::convex_polygon(quad, fill, egui::Stroke::NONE));
                }
                p.add(egui::Shape::line(line(|s| s.1), egui::Stroke::new(1.0, t.text_faint)));
                p.add(egui::Shape::line(net, egui::Stroke::new(1.5, t.accent)));
            } else {
                // Checking files (no transfer yet) shows what it is doing.
                let text = message.unwrap_or_else(|| active.first().map(|d| i18n::tr_dyn(d.activity()).to_string()).unwrap_or_default());
                p.text(rect.center(), egui::Align2::CENTER_CENTER, text, w::font(12.5), t.text_faint);
            }
        });
    }

    /// Settings → Downloads (below the automatic updates switch there).
    fn settings_card(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx) {
        if self.regions.is_none() && !self.probing {
            self.probing = true;
            ctx.send(client::Command::ProbeRegions);
        }
        ui.add_space(10.0);
        self.region_card(ui, t, ctx);
        ui.add_space(10.0);
        let s = &mut self.settings;
        w::card(t).show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new("dl-settings").num_columns(2).spacing(vec2(32.0, 14.0)).show(ui, |ui| {

                ui.label(w::text_medium(t!("Limit bandwidth"), 14.0, t.text));
                ui.horizontal(|ui| {
                    ui.add(super::settings::toggle(&mut s.limit_bandwidth));
                    ui.add_enabled(s.limit_bandwidth, egui::Slider::new(&mut s.limit_kbps, 256..=100_000).logarithmic(true).suffix(" KB/s"));
                });
                ui.end_row();

                ui.label(w::text_medium(t!("Check for game updates"), 14.0, t.text));
                ui.horizontal_wrapped(|ui| {
                    for minutes in UPDATE_CHECK_MINUTES {
                        if w::chip(ui, t, &update_check_label(minutes), s.update_check_minutes == minutes).clicked() {
                            s.update_check_minutes = minutes;
                        }
                    }
                });
                ui.end_row();

                ui.label(w::text_medium(t!("Allow downloads while playing"), 14.0, t.text));
                ui.add(super::settings::toggle(&mut s.while_playing));
                ui.end_row();

                ui.label(w::text_medium(t!("Only auto-update games between"), 14.0, t.text));
                ui.horizontal(|ui| {
                    ui.add(super::settings::toggle(&mut s.schedule));
                    ui.add_enabled_ui(s.schedule, |ui| {
                        ui.add(egui::DragValue::new(&mut s.schedule_from).range(0..=23).suffix(":00"));
                        ui.label("—");
                        ui.add(egui::DragValue::new(&mut s.schedule_to).range(0..=23).suffix(":00"));
                    });
                });
                ui.end_row();

                ui.label(w::text_medium(t!("Show speeds in bits per second"), 14.0, t.text));
                ui.add(super::settings::toggle(&mut s.show_bits));
                ui.end_row();

                ui.label(w::text_medium(t!("Parallel connections"), 14.0, t.text));
                ui.add(egui::Slider::new(&mut s.connections, 4..=48));
                ui.end_row();
            });
            ui.add_space(6.0);
            ui.label(w::text(t!("Aurora measures Steam's content servers and uses the fastest one, reuses unchanged parts of games when updating, and checks every piece as it arrives."), 12.5, t.text_faint));
        });
    }
}

impl Downloads {
    /// Every download region, measured from this PC, fastest first.
    fn region_card(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx) {
        w::card(t).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(w::text_semibold(t!("Download region"), 14.5, t.text));
                    ui.label(w::text(t!("Measured from this PC: each region downloads a piece of a real game, fastest first."), 12.5, t.text_dim));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_enabled_ui(!self.probing, |ui| {
                        if w::button(ui, t, Some(icons::REFRESH), if self.probing { t!("Measuring…") } else { t!("Measure again") }, w::Kind::Ghost, w::Size::Sm).clicked() {
                            self.probing = true;
                            ctx.send(client::Command::ProbeRegions);
                        }
                    });
                });
            });
            ui.add_space(8.0);
            let mut pick: Option<String> = None;
            let current = self.settings.region.clone();
            let mut option = |ui: &mut Ui, id: String, name: String, ping: Option<u32>, speed: Option<u32>, tier: Option<u8>| {
                let on = current == id;
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
                if on || resp.hovered() {
                    ui.painter().rect_filled(r, t.corner_small(), if on { t.accent.gamma_multiply(0.16) } else { t.surface_hover });
                }
                let dot = egui::pos2(r.left() + 14.0, r.center().y);
                ui.painter().circle_stroke(dot, 6.5, egui::Stroke::new(1.5, if on { t.accent } else { t.text_faint }));
                if on {
                    ui.painter().circle_filled(dot, 3.5, t.accent);
                }
                ui.painter().text(egui::pos2(r.left() + 30.0, r.center().y), egui::Align2::LEFT_CENTER, &name, w::font_medium(13.5), t.text);
                if let Some(tier) = tier {
                    let (label, color) = match tier {
                        3 => (t!("Fastest"), t.online),
                        2 => (t!("Fast"), t.online),
                        1 => (t!("Average"), t.away),
                        _ => (t!("Slow"), t.text_faint),
                    };
                    // Speed bars + label, then the measured speed (or ping).
                    let x = r.right() - 200.0;
                    for i in 0..4u8 {
                        let bar = Rect::from_min_size(egui::pos2(x + i as f32 * 6.0, r.center().y + 5.0 - (i as f32 + 1.0) * 3.0), vec2(4.0, (i as f32 + 1.0) * 3.0));
                        ui.painter().rect_filled(bar, 1.0, if i <= tier { color } else { t.raised });
                    }
                    ui.painter().text(egui::pos2(x + 30.0, r.center().y), egui::Align2::LEFT_CENTER, label, w::font(12.5), color);
                }
                let ping_text = match (speed, ping) {
                    (Some(0), _) => t!("didn't download").to_string(),
                    (Some(kb), _) => format!("{:.1} MB/s", kb as f32 / 1024.0),
                    (None, Some(ms)) => format!("{ms} ms"),
                    (None, None) if tier.is_some() => t!("unreachable").to_string(),
                    (None, None) => String::new(),
                };
                ui.painter().text(egui::pos2(r.right() - 12.0, r.center().y), egui::Align2::RIGHT_CENTER, ping_text, w::font(12.5), t.text_dim);
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    pick = Some(id);
                }
            };
            option(ui, "auto".into(), t!("Automatic (recommended)").to_string(), None, None, None);
            match &self.regions {
                None => {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().color(t.accent));
                        ui.label(w::text(t!("Measuring every region…"), 12.5, t.text_faint));
                    });
                }
                Some(list) => {
                    // The whole list, fastest first (no tiny scroll box).
                    for r in list {
                        let id = if r.cell_id == 0 { format!("host:{}", r.host) } else { r.cell_id.to_string() };
                        option(ui, id, r.name.clone(), r.ping_ms, r.speed_kbps, Some(r.speed_tier()));
                    }
                }
            }
            if let Some(id) = pick {
                self.settings.region = id;
                ctx.send(region_command(&self.settings.region));
            }
        });
    }
}

/// "auto", a Steam cell id, or "host:<name>" for a partner CDN.
fn region_command(region: &str) -> client::Command {
    match region.strip_prefix("host:") {
        Some(host) => client::Command::DownloadRegion { cell_id: None, host: Some(host.to_string()) },
        None => client::Command::DownloadRegion { cell_id: region.parse().ok(), host: None },
    }
}

fn row(ui: &mut Ui, t: &Theme, ctx: &mut Ctx, app_id: u32, name: &str, status: &str, size: &str, pending: bool) {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 74.0), Sense::click());
    let hover = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.1);
    ui.painter().rect_filled(rect, t.corner(), w::mix(t.surface, t.surface_hover, hover));
    // Click opens the game; right-click has Steam's usual actions.
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.clicked() {
        ctx.navigate("library", Some(app_id.to_string()));
    }
    resp.context_menu(|ui| {
        ui.set_min_width(220.0);
        let mut go = |ui: &mut Ui, icon: &str, label: &str, arg: String| {
            if ui.button(format!("{icon}   {label}")).clicked() {
                ctx.navigate("library", Some(arg));
                ui.close();
            }
        };
        go(ui, icons::BOOKS, t!("Open game page"), app_id.to_string());
        go(ui, icons::NOTE, t!("See what's new"), format!("news:{app_id}"));
        go(ui, icons::SHIELD, t!("Verify game files"), format!("verify:{app_id}"));
        go(ui, icons::SLIDERS, t!("Properties…"), format!("props:{app_id}"));
        if ui.button(format!("{}   {}", icons::FOLDER, t!("Browse local files"))).clicked() {
            if let Some(g) = ctx.local.games.iter().find(|g| g.app_id == app_id) {
                local::open_folder(&g.install_dir);
            }
            ui.close();
        }
    });
    let img = Rect::from_min_size(rect.min + vec2(10.0, 10.0), vec2(116.0, 54.0));
    w::image_or_skeleton(ui, t, img, &art::header(app_id), t.corner_small());
    let mut c = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_max(egui::pos2(img.right() + 16.0, rect.top()), rect.max - vec2(14.0, 0.0))).layout(Layout::left_to_right(Align::Center)));
    c.vertical(|ui| {
        ui.add_space(14.0);
        ui.label(w::text_semibold(name, 15.0, t.text));
        ui.label(w::text(format!("{status}  ·  {size}"), 12.5, if pending { t.away } else { t.text_dim }));
    });
    c.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if pending {
            if w::button(ui, t, Some(icons::DOWNLOAD), t!("Update"), w::Kind::Primary, w::Size::Sm).clicked() && !ctx.request(&format!("update:{app_id}")) {
                // No library to ask (turned off): its page does it.
                ctx.navigate("library", Some(format!("update:{app_id}")));
            }
        } else if w::button(ui, t, Some(icons::NOTE), t!("What's new"), w::Kind::Ghost, w::Size::Sm).clicked() {
            ctx.navigate("library", Some(format!("news:{app_id}")));
        }
    });
    ui.add_space(8.0);
}

/// Things that didn't stop the download but are worth knowing, like a part
/// of the game the account's license doesn't include (Steam skips those too).
fn notes(ui: &mut Ui, t: &Theme, d: &model::DownloadStatus) {
    if d.notes.is_empty() {
        return;
    }
    let text = if d.notes.len() == 1 {
        t!("1 part of this game was skipped: {why}", why = d.notes[0])
    } else {
        t!("{n} parts of this game were skipped (your license doesn't include them)", n = d.notes.len())
    };
    ui.label(w::text(format!("{}  {text}", ui::icons::INFO), 12.0, t.text_faint)).on_hover_text(d.notes.join("\n"));
}

#[test]
fn sign_in_resends_the_saved_update_interval_even_when_off() {
    let mut downloads = Downloads::new(Default::default());
    let old: DownloadSettings = serde_json::from_str("{}").unwrap();
    assert_eq!(old.update_check_minutes, 60);
    for minutes in UPDATE_CHECK_MINUTES {
        downloads.settings.update_check_minutes = minutes;
        downloads.sent_update_check = Some(minutes);
        downloads.reset_session();
        assert_eq!(downloads.sent_update_check, None);
        assert_eq!(downloads.settings.update_check_minutes, minutes);
    }
}
