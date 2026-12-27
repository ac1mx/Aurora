//! The game Properties window (a separate OS window, like Steam's).

use ui::widgets::EditMenu;
use super::{GameSettings, Library};
use client::Command;
use egui::{Align, Layout, Margin, Sense, Ui, vec2};
use extensions::{Action, Ctx};
use i18n::t;
use model::{AppId, InstalledGame, OwnedApp, art};
use std::sync::{Arc, Mutex};
use store::events::WorkshopItem as RemoteItem;
use ui::{Theme, icons, widgets as w};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum PropTab {
    #[default]
    General,
    #[cfg(not(windows))]
    Compatibility,
    Updates,
    Files,
    Betas,
    Dlc,
    Controller,
    Workshop,
    Privacy,
    Customization,
}

const TABS: &[(PropTab, &str)] = &[
    (PropTab::General, "General"),
    #[cfg(not(windows))]
    (PropTab::Compatibility, "Compatibility"),
    (PropTab::Updates, "Updates"),
    (PropTab::Files, "Installed files"),
    (PropTab::Betas, "Versions & betas"),
    (PropTab::Dlc, "DLC"),
    (PropTab::Controller, "Controller"),
    (PropTab::Workshop, "Workshop"),
    (PropTab::Privacy, "Privacy"),
    (PropTab::Customization, "Customization"),
];

/// The tabs a non-Steam game has.
const NON_STEAM_TABS: [PropTab; 2] = [PropTab::General, PropTab::Customization];

#[derive(Default)]
pub struct Props {
    pub app: AppId,
    pub tab: PropTab,
    pub workshop: Option<Arc<Mutex<Option<Vec<RemoteItem>>>>>,
    /// Workshop tab: search, sort, and items picked for batch unsubscribe.
    pub ws_search: String,
    pub ws_sort: WsSort,
    /// 0 any size, 1 under 100 MB, 2 100 MB to 1 GB, 3 over 1 GB.
    pub ws_size: u8,
    pub ws_selecting: bool,
    pub ws_selected: std::collections::BTreeSet<u64>,
    pub ws_confirm: bool,
    pub(super) uninstall_dir: Option<std::path::PathBuf>,
    pub dlc_search: String,
    /// A non-Steam game's name while it's typed (it can be empty for a moment).
    pub name_edit: Option<String>,
    pub(super) storage_dialog: Option<super::super::storage_ui::StorageDialog>,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum WsSort {
    #[default]
    Updated,
    Name,
    Size,
}

fn custom_art_kind_id(kind: &str) -> Option<u8> {
    match kind {
        "capsule" => Some(0),
        "hero" => Some(1),
        "logo" => Some(2),
        _ => None,
    }
}

const CUSTOM_ART_REVALIDATE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

static CUSTOM_ART_CACHE: std::sync::LazyLock<
    Mutex<std::collections::HashMap<(AppId, u8), (Option<String>, std::time::Instant)>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

fn invalidate_custom_art(app: AppId, kind: &str) {
    if let Some(k) = custom_art_kind_id(kind) {
        if let Ok(mut map) = CUSTOM_ART_CACHE.lock() {
            map.remove(&(app, k));
        }
    }
}

fn probe_custom_art(app: AppId, kind: &str) -> Option<String> {
    let dir = client::store::config_dir().join("custom-art").join(app.to_string());
    ["png", "jpg", "jpeg", "webp"]
        .iter()
        .map(|ext| dir.join(format!("{kind}.{ext}")))
        .find(|p| p.exists())
        .map(|p| crate::local_art::uri(&p))
}

/// Custom art the user picked for a game (capsule, hero, logo).
/// Cached in memory per `(AppId, kind)` with a short revalidation TTL and
/// invalidated immediately on Change/Reset to eliminate per-frame `stat()` calls
/// while still picking up edits made from another Aurora instance.
pub fn custom_art(app: AppId, kind: &str) -> Option<String> {
    let Some(k) = custom_art_kind_id(kind) else {
        return probe_custom_art(app, kind);
    };
    if let Ok(map) = CUSTOM_ART_CACHE.lock() {
        if let Some((cached, at)) = map.get(&(app, k))
            && at.elapsed() < CUSTOM_ART_REVALIDATE_TTL
        {
            return cached.clone();
        }
    }
    let found = probe_custom_art(app, kind);
    if let Ok(mut map) = CUSTOM_ART_CACHE.lock() {
        map.insert((app, k), (found.clone(), std::time::Instant::now()));
    }
    found
}

pub fn capsule(app: AppId) -> String {
    custom_art(app, "capsule").unwrap_or_else(|| art::capsule(app))
}
pub fn hero(app: AppId) -> String {
    custom_art(app, "hero").unwrap_or_else(|| art::hero(app))
}
pub fn logo(app: AppId) -> String {
    custom_art(app, "logo").unwrap_or_else(|| art::logo(app))
}

/// Big Picture saves "Native" or "Default Proton" even when that is what runs
/// without a choice; here both count as no choice. `native` is
/// [`client::native_build`]'s answer.
#[cfg(not(windows))]
fn is_default_choice(saved: &str, native: Option<(bool, bool)>) -> bool {
    match native {
        Some((true, _)) => saved == client::NATIVE,
        Some((false, windows)) => windows && saved == client::DEFAULT_PROTON,
        None => false,
    }
}

#[cfg(all(test, not(windows)))]
mod compatibility_tests {
    use super::is_default_choice;

    #[test]
    fn choices_saved_by_big_picture_match_the_default_row() {
        assert!(is_default_choice(client::NATIVE, Some((true, true))));
        assert!(is_default_choice(client::NATIVE, Some((true, false))));
        assert!(is_default_choice(client::DEFAULT_PROTON, Some((false, true))));
        // Real overrides stay.
        assert!(!is_default_choice(client::DEFAULT_PROTON, Some((true, true))));
        assert!(!is_default_choice(client::NATIVE, Some((false, true))));
        assert!(!is_default_choice("proton_10", Some((true, true))));
        assert!(!is_default_choice(client::NATIVE, None));
    }
}

impl Library {
    pub(super) fn properties_window(&mut self, ui: &Ui, t: &Theme, ctx: &mut Ctx) {
        let Some(app_id) = self.props.as_ref().map(|p| p.app) else { return };
        // On a cold properties deep link let the root upload its font atlas
        // before the immediate child viewport paints with the same texture.
        if ui.ctx().cumulative_frame_nr() == 0 {
            ui.ctx().request_repaint();
            return;
        }
        let custom = self.custom_index(app_id);
        let name = custom.map(|i| self.custom[i].name.clone()).or_else(|| ctx.state.app_name(app_id).map(String::from)).or_else(|| ctx.local.games.iter().find(|g| g.app_id == app_id).map(|g| g.name.clone())).unwrap_or_default();
        let installed = ctx.local.games.iter().find(|g| g.app_id == app_id).cloned();
        let owned = ctx.state.apps.as_ref().and_then(|a| a.get(&app_id)).cloned();
        let builder = egui::ViewportBuilder::default().with_title(&name).with_inner_size([860.0, 620.0]).with_min_inner_size([700.0, 480.0]);
        let mut close = false;
        ui.ctx().show_viewport_immediate(egui::ViewportId::from_hash_of(("props", app_id)), builder, |ui, _| {
            let confirming = self.props.as_ref().is_some_and(|p| p.uninstall_dir.is_some());
            if ui.input(|i| i.viewport().close_requested() || (!confirming && i.key_pressed(egui::Key::Escape))) {
                close = true;
            }
            crate::backdrop::solid_base(ui, t);
            egui::Panel::left("props-nav")
                .exact_size(210.0)
                .resizable(false)
                .frame(egui::Frame::new().fill(t.chrome).inner_margin(Margin::same(14)))
                .show(ui, |ui| {
                    let current = self.props.as_ref().map(|p| p.tab).unwrap_or_default();
                    for &(tab, label) in TABS {
                        if custom.is_some() && !NON_STEAM_TABS.contains(&tab) {
                            continue;
                        }
                        let r = ui.add(egui::Button::selectable(current == tab, w::text_medium(i18n::tr_dyn(label), 14.0, t.text)).min_size(vec2(ui.available_width(), 34.0)));
                        if r.clicked() {
                            if let Some(p) = &mut self.props {
                                p.tab = tab;
                            }
                        }
                    }
                });
            egui::CentralPanel::default().frame(egui::Frame::new().fill(t.bg).inner_margin(Margin::same(22))).show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    let tab = self.props.as_ref().map(|p| p.tab).unwrap_or_default();
                    ui.label(w::text_bold(i18n::tr_dyn(TABS.iter().find(|x| x.0 == tab).map(|x| x.1).unwrap_or("")), 24.0, t.text));
                    ui.add_space(10.0);
                    match tab {
                        PropTab::General if let Some(i) = custom => self.tab_non_steam(ui, t, i),
                        PropTab::General => {
                            self.tab_cloud(ui, t, ctx, app_id, &name, installed.as_ref(), owned.as_ref());
                            self.tab_general(ui, t, ctx, app_id, owned.as_ref());
                        }
                        #[cfg(not(windows))]
                        PropTab::Compatibility => self.tab_compatibility(ui, t, app_id, installed.as_ref(), owned.as_ref()),
                        PropTab::Updates => self.tab_updates(ui, t, ctx, app_id, installed.as_ref(), owned.as_ref()),
                        PropTab::Files => self.tab_files(ui, t, ctx, app_id, installed.as_ref()),
                        PropTab::Betas => self.tab_betas(ui, t, ctx, app_id, installed.as_ref(), owned.as_ref()),
                        PropTab::Controller => self.tab_controller(ui, t, ctx, app_id),
                        PropTab::Dlc => self.tab_dlc(ui, t, ctx, app_id, installed.as_ref(), owned.as_ref()),
                        PropTab::Workshop => self.tab_workshop(ui, t, ctx, app_id, installed.as_ref()),
                        PropTab::Privacy => self.tab_privacy(ui, t, ctx, app_id),
                        PropTab::Customization => self.tab_custom(ui, t, app_id, custom.is_some()),
                    }
                });
            });
            if ctx.state.moving.contains_key(&app_id)
                || ctx.state.backing_up.contains_key(&app_id)
                || ctx.state.restoring.is_some()
            {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
            }
            if let Some(dir) = self.props.as_mut().and_then(|p| p.uninstall_dir.take())
                && let Some(game) = installed.as_ref().filter(|g| g.install_dir == dir)
                && !self.confirm_uninstall(ui, t, ctx, &name, game)
                && let Some(p) = &mut self.props
            {
                p.uninstall_dir = Some(dir);
            }
            if let Some(mut dlg) = self.props.as_mut().and_then(|p| p.storage_dialog.take())
                && dlg.show(ui, t, ctx, "props")
                && let Some(p) = &mut self.props
            {
                p.storage_dialog = Some(dlg);
            }
        });
        if close {
            self.props = None;
        }
    }

    /// A non-Steam game's name and launch options, and the program it starts.
    fn tab_non_steam(&mut self, ui: &mut Ui, t: &Theme, i: usize) {
        let (Some(p), Some(g)) = (&mut self.props, self.custom.get_mut(i)) else { return };
        ui.label(w::text_medium(t!("Display name"), 12.5, t.text_dim));
        let name = p.name_edit.get_or_insert_with(|| g.name.clone());
        if ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY).margin(vec2(10.0, 8.0))).with_edit_menu().changed() && !name.trim().is_empty() {
            g.name = name.trim().to_string();
        }
        ui.add_space(6.0);
        ui.label(w::text_medium(t!("Launch options"), 12.5, t.text_dim));
        ui.add(egui::TextEdit::singleline(&mut g.args).desired_width(f32::INFINITY).margin(vec2(10.0, 8.0))).with_edit_menu();
        ui.add_space(6.0);
        ui.label(w::text_medium(t!("Program"), 12.5, t.text_dim));
        ui.add(egui::Label::new(w::text(&g.exe, 13.0, t.text_faint).monospace()).wrap());
    }

    fn settings_mut(&mut self, app: AppId) -> &mut GameSettings {
        self.games.entry(app).or_default()
    }

    /// Steam Cloud, as in Steam's Properties: toggle, usage, sync now.
    #[allow(clippy::too_many_arguments)]
    fn tab_cloud(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx, app: AppId, name: &str, installed: Option<&InstalledGame>, owned: Option<&OwnedApp>) {
        let Some(cfg) = owned.and_then(|o| o.cloud.clone()) else { return };
        // Usage comes from a look-only check, once per window.
        if let Some(g) = installed {
            if !ctx.state.cloud.contains_key(&app) && !ctx.state.cloud_syncing.contains(&app) && self.cloud_checked.insert(app) {
                ctx.send(Command::CloudSync { app_id: app, install_dir: g.install_dir.clone(), mode: client::cloud::Mode::Check, keep_local: vec![], keep_cloud: vec![], then_launch: None });
            }
        }
        let report = ctx.state.cloud.get(&app).cloned();
        let syncing = ctx.state.cloud_syncing.contains(&app);
        let mut changed = false;
        ui.label(w::text_semibold(t!("Cloud saves"), 16.0, t.text));
        ui.label(w::text(t!("Steam Cloud keeps your game data the same on every PC."), 12.5, t.text_dim));
        ui.add_space(6.0);
        w::panel(t).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let s = self.games.entry(app).or_default();
                let mut on = !s.cloud_off;
                ui.add(egui::Label::new(w::text(t!("Keep saves for “{name}” in sync with Steam Cloud", name = name), 14.0, t.text)).wrap());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(crate::builtin::settings::toggle(&mut on)).changed() {
                        s.cloud_off = !on;
                        changed = true;
                    }
                });
            });
        });
        // Used / available, like Steam.
        let quota = report.as_ref().map(|r| r.quota_bytes).filter(|q| *q > 0).unwrap_or(cfg.quota);
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(w::text_semibold(t!("Available: {size}", size = ui::bytes(quota)), 12.5, t.accent));
                ui.label(w::text("/", 12.5, t.text_faint));
                let used = report.as_ref().map(|r| ui::bytes(r.cloud_bytes)).unwrap_or_else(|| "…".into());
                ui.label(w::text(t!("Used: {size}", size = used), 12.5, t.text_dim));
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
            if let Some(g) = installed {
                ui.add_enabled_ui(!syncing, |ui| {
                    if w::button(ui, t, Some(icons::REFRESH), if syncing { t!("Syncing…") } else { t!("Sync now") }, w::Kind::Secondary, w::Size::Sm).clicked() {
                        ctx.send(Command::CloudSync { app_id: app, install_dir: g.install_dir.clone(), mode: client::cloud::Mode::Sync, keep_local: vec![], keep_cloud: vec![], then_launch: None });
                    }
                });
            }
            let backups = client::cloud::backups_dir(app);
            if backups.exists() && w::button(ui, t, Some(icons::FOLDER), t!("Backups of replaced saves"), w::Kind::Ghost, w::Size::Sm).clicked() {
                local::open_folder(&backups);
            }
            if let Some(r) = &report {
                let text = if !r.conflicts.is_empty() {
                    t!("{n} files changed both here and in the cloud", n = r.conflicts.len())
                } else if r.uploaded + r.downloaded > 0 {
                    t!("Synced {when}: {up} up, {down} down", when = ui::ago(r.finished), up = r.uploaded, down = r.downloaded)
                } else {
                    t!("{n} files in the cloud · checked {when}", n = r.cloud_files, when = ui::ago(r.finished))
                };
                ui.label(w::text(text, 12.5, if r.conflicts.is_empty() { t.text_faint } else { t.away }));
            }
        });
        if let Some(r) = &report {
            for path in &r.blocked {
                ui.add(egui::Label::new(w::text(t!("Steam Cloud can't sync {path}: it's a link or can't be read. Saves in it stay on this PC only.", path = path), 12.5, t.away)).wrap());
            }
            if r.skipped > 0 && installed.is_some() {
                ui.add(egui::Label::new(w::text(t!("{n} files in the cloud have no place on this PC (another system's saves) and were left alone", n = r.skipped), 12.5, t.text_faint)).wrap());
            }
        }
        if let (Some(r), Some(g)) = (&report, installed) {
            if !r.conflicts.is_empty() {
                ui.horizontal(|ui| {
                    let names: Vec<String> = r.conflicts.iter().map(|c| c.name.clone()).collect();
                    if w::button(ui, t, Some(icons::DOWNLOAD), t!("Use the cloud's saves"), w::Kind::Secondary, w::Size::Sm).clicked() {
                        ctx.send(Command::CloudSync { app_id: app, install_dir: g.install_dir.clone(), mode: client::cloud::Mode::Sync, keep_local: vec![], keep_cloud: names.clone(), then_launch: None });
                    }
                    if w::button(ui, t, Some(icons::DESKTOP), t!("Keep this PC's saves"), w::Kind::Secondary, w::Size::Sm).clicked() {
                        ctx.send(Command::CloudSync { app_id: app, install_dir: g.install_dir.clone(), mode: client::cloud::Mode::Sync, keep_local: names, keep_cloud: vec![], then_launch: None });
                    }
                });
            }
        }
        if let (Some(r), Some(g)) = (&report, installed) {
            self.cloud_file_list(ui, t, ctx, app, r, &g.install_dir, syncing);
        }
        ui.add_space(14.0);
        if changed {
            self.send_cloud_settings(ctx);
        }
    }

    /// The game's files in Steam Cloud, each with a delete button, like
    /// Steam's "View Steam Cloud" page but inside Aurora.
    #[allow(clippy::too_many_arguments)]
    fn cloud_file_list(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx, app: AppId, r: &model::CloudReport, install_dir: &std::path::Path, syncing: bool) {
        if r.files.is_empty() {
            return;
        }
        ui.add_space(8.0);
        let open = self.cloud_files_open.contains(&app);
        ui.horizontal(|ui| {
            let label = t!("Files in the cloud ({n})", n = r.files.len());
            if w::button(ui, t, Some(if open { icons::CARET_DOWN } else { icons::CARET_RIGHT }), &label, w::Kind::Ghost, w::Size::Sm).clicked() {
                if open {
                    self.cloud_files_open.remove(&app);
                } else {
                    self.cloud_files_open.insert(app);
                }
            }
            if open {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_enabled_ui(!syncing, |ui| {
                        if w::button(ui, t, Some(icons::TRASH), t!("Delete all"), w::Kind::Ghost, w::Size::Sm).clicked() {
                            let names = r.files.iter().map(|f| f.raw.clone()).collect();
                            self.cloud_delete = Some((app, names, t!("all {n} files", n = r.files.len()).to_string()));
                        }
                    });
                });
            }
        });
        if open {
            w::panel(t).show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::vertical().id_salt(("cloud_files", app)).max_height(260.0).show(ui, |ui| {
                    for f in &r.files {
                        ui.horizontal(|ui| {
                            ui.label(w::text(icons::NOTE, 13.0, t.text_faint));
                            let when = if f.time > 0 { ui::ago(f.time) } else { String::new() };
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.add_enabled_ui(!syncing, |ui| {
                                    if w::icon_button_sized(ui, t, icons::TRASH, &t!("Delete from Steam Cloud"), false, 0, 22.0).clicked() {
                                        self.cloud_delete = Some((app, vec![f.raw.clone()], f.name.clone()));
                                    }
                                });
                                ui.label(w::text(when, 12.0, t.text_faint));
                                ui.label(w::text(ui::bytes(f.size), 12.0, t.text_dim));
                                ui.add(egui::Label::new(w::text(&f.name, 12.5, t.text)).truncate()).on_hover_text(&f.name);
                            });
                        });
                    }
                });
            });
        }
        // Confirm before anything leaves the cloud: other PCs lose it too.
        let Some((who, names, what)) = self.cloud_delete.clone() else { return };
        if who != app {
            return;
        }
        let mut close = false;
        w::modal(ui.ctx(), egui::Id::unique(("cloud_delete", app))).show(ui.ctx(), |ui| {
            ui.set_width(440.0);
            ui.label(w::text(icons::TRASH, 28.0, t.danger));
            ui.label(w::text_bold(t!("Delete {what} from Steam Cloud?", what = what), 18.0, t.text));
            ui.add_space(4.0);
            ui.add(egui::Label::new(w::text(t!("Your other PCs won't get it any more. The copy on this PC stays, and Aurora won't upload it again."), 13.0, t.text_dim)).wrap());
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if w::button(ui, t, Some(icons::TRASH), t!("Delete"), w::Kind::Danger, w::Size::Md).clicked() {
                    ctx.send(Command::CloudDelete { app_id: app, install_dir: install_dir.to_path_buf(), names: names.clone() });
                    close = true;
                }
                if w::button(ui, t, None, t!("Cancel"), w::Kind::Secondary, w::Size::Md).clicked() {
                    close = true;
                }
            });
        });
        if close {
            self.cloud_delete = None;
        }
    }

    /// DLC, like Steam's tab: choose which to install, with size.
    fn tab_dlc(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx, app: AppId, installed: Option<&InstalledGame>, owned: Option<&OwnedApp>) {
        let mut dlc: Vec<OwnedApp> = ctx.state.apps.as_ref().map(|a| a.values().filter(|d| d.is_dlc() && d.parent == Some(app)).cloned().collect()).unwrap_or_default();
        dlc.sort_by_key(|d| d.name.to_lowercase());
        ui.horizontal(|ui| {
            if w::button(ui, t, Some(icons::STORE), t!("More in store"), w::Kind::Secondary, w::Size::Md).clicked() {
                ctx.navigate("store", Some(format!("app:{app}")));
            }
            let search = &mut self.props.as_mut().expect("open").dlc_search;
            w::search(ui, t, search, &t!("Search…"), 260.0);
        });
        ui.add_space(10.0);
        if dlc.is_empty() {
            ui.label(w::text(t!("You don't own any DLC for this game."), 13.5, t.text_faint));
            return;
        }
        let q = self.props.as_ref().map(|p| p.dlc_search.trim().to_lowercase()).unwrap_or_default();
        // Size of each DLC's own content, from the game's depots.
        let size_of = |d: AppId| -> u64 { owned.map(|o| o.depots.iter().filter(|x| x.dlc_app == Some(d)).filter_map(|x| x.manifest("public").map(|m| m.1)).sum()).unwrap_or(0) };
        let mut changed = false;
        // What's on disk now: a DLC with content counts as installed when its
        // depots are (an update keeps those; ticking adds, unticking removes).
        let on_disk: Vec<local::manage::InstalledDepot> = installed.map(local::manage::installed_depots).unwrap_or_default();
        let has_content = |d: AppId| owned.is_some_and(|o| o.depots.iter().any(|x| x.dlc_app == Some(d)));
        let is_installed = |d: AppId| on_disk.iter().any(|x| x.dlc_app == Some(d));
        egui::Frame::new().fill(t.surface).corner_radius(t.corner_small()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add_space(14.0);
                ui.add_sized(vec2(70.0, 30.0), egui::Label::new(w::caption_text(&t, t!("INSTALL"))));
                ui.add_sized(vec2((ui.available_width() - 110.0).max(0.0), 30.0), egui::Label::new(w::caption_text(&t, t!("NAME"))));
                ui.label(w::caption_text(&t, t!("SIZE")));
            });
            for d in dlc.iter().filter(|d| q.is_empty() || d.name.to_lowercase().contains(&q)) {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.add_space(30.0);
                    let s = self.games.entry(app).or_default();
                    let mut on = if installed.is_some() && has_content(d.app_id) {
                        (is_installed(d.app_id) && !s.disabled_dlc.contains(&d.app_id)) || s.enabled_dlc.contains(&d.app_id)
                    } else {
                        // Not installed yet: a new install gets owned DLC unless unticked.
                        !s.disabled_dlc.contains(&d.app_id)
                    };
                    if w::check(ui, t, &mut on, "").changed() {
                        if on {
                            s.disabled_dlc.remove(&d.app_id);
                            s.enabled_dlc.insert(d.app_id);
                        } else {
                            s.disabled_dlc.insert(d.app_id);
                            s.enabled_dlc.remove(&d.app_id);
                        }
                        changed = true;
                    }
                    ui.add_space(22.0);
                    // DLC without its own art shows the game's, with a DLC badge, like Steam.
                    let (r, _) = ui.allocate_exact_size(vec2(96.0, 45.0), Sense::hover());
                    let own = d.store_assets && w::paint_cover(ui, r, &art::header(d.app_id), t.corner_small());
                    if !own {
                        w::image_or_skeleton(ui, t, r, &art::header(app), t.corner_small());
                        let badge = egui::Rect::from_min_size(r.min, vec2(28.0, 14.0));
                        ui.painter().rect_filled(badge, egui::CornerRadius { nw: 4, se: 4, ne: 0, sw: 0 }, t.accent_2);
                        ui.painter().text(badge.center(), egui::Align2::CENTER_CENTER, "DLC", w::font_bold(9.0), egui::Color32::WHITE);
                    }
                    ui.add_space(8.0);
                    ui.add_sized(vec2((ui.available_width() - 100.0).max(0.0), 45.0), egui::Label::new(w::text_medium(&d.name, 13.5, t.text)).wrap());
                    let size = size_of(d.app_id);
                    ui.label(w::text(if size > 0 { ui::bytes(size) } else { "—".into() }, 12.5, t.text_dim));
                });
            }
            ui.add_space(6.0);
        });
        if changed {
            ctx.toast(t!("DLC choice saved. Apply now to download or remove it, or it applies on the next update."));
        }
        if let Some(g) = installed {
            ui.add_space(10.0);
            let running = ctx.state.downloads.get(&app).is_some_and(|d| !matches!(d.phase, model::DownloadPhase::Done | model::DownloadPhase::Failed) && !d.verifying());
            let hint = if running { t!("Restarts the running download with your DLC choice") } else { t!("Downloads ticked DLC and removes unticked DLC") };
            if w::button(ui, t, Some(icons::DOWNLOAD), t!("Apply now"), w::Kind::Primary, w::Size::Sm).on_hover_text(hint).clicked() {
                // A running download has its file list fixed: start it again.
                if running {
                    ctx.send(Command::CancelDownload { app_id: app });
                }
                self.queue_install(ctx, app, Some(g.library.clone()));
            }
        }
    }

    fn tab_general(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx, app: AppId, owned: Option<&OwnedApp>) {
        let steam_opts = ctx.local.steam_launch_options.get(&app).cloned();
        let entries = owned.zip(ctx.local.games.iter().find(|g| g.app_id == app)).map(|(o, g)| client::launch_entries(o, &g.install_dir)).unwrap_or_default();
        let mut imported = false;
        let s = self.settings_mut(app);
        section(ui, t, t!("Launch options"), t!("Extra arguments added when the game starts. As in Steam, %command% stands for the game: MANGOHUD=1 gamemoderun %command% -novid"), |ui| {
            ui.add(egui::TextEdit::singleline(&mut s.args).hint_text("MANGOHUD=1 %command% -novid").desired_width(f32::INFINITY).margin(vec2(10.0, 8.0))).with_edit_menu();
            if let Some(opts) = steam_opts.as_deref().filter(|o| o.trim() != s.args.trim()) {
                ui.add_space(6.0);
                if w::button(ui, t, Some(icons::DOWNLOAD), t!("Import from Steam"), w::Kind::Secondary, w::Size::Sm)
                    .on_hover_text(opts)
                    .clicked()
                {
                    s.args = opts.to_string();
                    imported = true;
                }
            }
        });
        if imported {
            ctx.toast(t!("Imported launch options from Steam"));
        }
        section(
            ui,
            t,
            t!("Launch route"),
            t!("Choose whether this game starts through the windowless Steam host or the official Steam client."),
            |ui| {
                let label = |route: client::LaunchRoute| match route {
                    client::LaunchRoute::Auto => t!("Auto"),
                    client::LaunchRoute::OfficialSteam => t!("Official Steam client"),
                    client::LaunchRoute::WindowlessHost => t!("Windowless Steam host"),
                };
                let before = s.launch_route;
                egui::ComboBox::from_id_salt(("game-launch-route", app))
                    .selected_text(label(s.launch_route))
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for route in [
                            client::LaunchRoute::Auto,
                            client::LaunchRoute::OfficialSteam,
                            client::LaunchRoute::WindowlessHost,
                        ] {
                            ui.selectable_value(&mut s.launch_route, route, label(route));
                        }
                    });
                if s.launch_route != before {
                    client::set_app_launch_route(app, s.launch_route);
                }
            },
        );
        if entries.len() > 1 || !s.launch_entry.is_empty() {
            section(ui, t, t!("What to start"), t!("This game comes with several ways to start it, such as another renderer or a safe mode. When the official Steam client starts the game, it uses its own choice."), |ui| {
                let label = |o: &model::LaunchOption| {
                    let command = client::launch_entry_key(o);
                    if o.description.is_empty() { command } else { format!("{} ({command})", o.description) }
                };
                let current = entries.iter().find(|o| client::launch_entry_key(o) == s.launch_entry).map_or_else(|| if s.launch_entry.is_empty() { t!("Automatic").to_string() } else { s.launch_entry.clone() }, label);
                egui::ComboBox::from_id_salt(("game-launch-entry", app)).selected_text(current).width(360.0).show_ui(ui, |ui| {
                    let mut changed = ui.selectable_value(&mut s.launch_entry, String::new(), t!("Automatic")).changed();
                    for o in &entries {
                        changed |= ui.selectable_value(&mut s.launch_entry, client::launch_entry_key(o), label(o)).changed();
                    }
                    if changed {
                        client::set_app_launch_entry(app, &s.launch_entry);
                    }
                });
            });
        }
        section(ui, t, t!("In-game overlay"), t!("Open friends and chat with Shift+Tab while playing."), |ui| {
            if ui.add(crate::builtin::settings::toggle(&mut s.overlay_on)).changed() {
                client::set_app_overlay(app, s.overlay_on);
            }
        });
        let langs: Vec<String> = {
            let mut v: Vec<String> = owned.map(|o| o.depots.iter().map(|d| d.language.clone()).filter(|l| !l.is_empty()).collect()).unwrap_or_default();
            v.sort();
            v.dedup();
            v
        };
        if !langs.is_empty() {
            section(ui, t, t!("Language"), t!("Which language to download for this game."), |ui| {
                let current = if s.language.is_empty() { t!("Same as Aurora").to_string() } else { s.language.clone() };
                egui::ComboBox::from_id_salt(("game-lang", app)).selected_text(current).width(240.0).show_ui(ui, |ui| {
                    ui.selectable_value(&mut s.language, String::new(), t!("Same as Aurora"));
                    for l in &langs {
                        ui.selectable_value(&mut s.language, l.clone(), l);
                    }
                });
            });
        }
    }

    #[cfg(not(windows))]
    fn tab_compatibility(&mut self, ui: &mut Ui, t: &Theme, app: AppId, installed: Option<&InstalledGame>, owned: Option<&OwnedApp>) {
        let builds = client::proton_builds();
        let native = owned.zip(installed).and_then(|(o, g)| client::native_build(o, &g.install_dir));
        let current = client::app_proton(app).filter(|saved| !is_default_choice(saved, native));
        let default = match client::default_proton(app) {
            Some(d) => t!("Default ({tool})", tool = d),
            None => t!("Default").to_string(),
        };
        let mut choices: Vec<(Option<String>, String)> = Vec::new();
        match native {
            Some((by_default, windows)) => {
                choices.push(((!by_default).then(|| client::NATIVE.to_string()), t!("Native (Linux)").to_string()));
                if windows {
                    choices.push((by_default.then(|| client::DEFAULT_PROTON.to_string()), default));
                    for (name, display) in &builds {
                        choices.push((Some(name.clone()), display.clone()));
                    }
                }
            }
            None => {
                choices.push((None, default));
                for (name, display) in &builds {
                    choices.push((Some(name.clone()), display.clone()));
                }
            }
        }
        let mut selected = choices.iter().position(|(choice, _)| match (current.as_deref(), choice.as_deref()) {
            (None, None) => true,
            (Some(saved), Some(name)) => saved.eq_ignore_ascii_case(name),
            _ => false,
        });
        let heading = if native.is_some() { t!("Run with:") } else { t!("Run with this Proton:") };
        section(ui, t, t!("Launch preference"), heading, |ui| {
            if selected.is_none() && current.is_some() {
                ui.add(egui::Label::new(w::text(t!("The saved compatibility choice is unavailable for this installation."), 12.5, t.text_dim)).wrap());
                ui.add_space(4.0);
            }
            for (idx, (choice, label)) in choices.iter().enumerate() {
                if w::radio_value(ui, t, &mut selected, Some(idx), label).changed() {
                    client::set_app_proton(app, choice.clone());
                }
            }
            if builds.is_empty() && !matches!(native, Some((_, false))) {
                ui.add_space(4.0);
                ui.label(w::text(t!("No installed Proton versions found."), 12.5, t.text_dim));
            }
        });
        if let Some(g) = installed
            && let Some(pfx) = local::compat::prefix_dir(&g.install_dir, app)
        {
            let path = pfx.display().to_string();
            section(ui, t, t!("Proton prefix"), &path, |ui| {
                if w::button(ui, t, Some(icons::FOLDER), t!("Browse Proton prefix"), w::Kind::Secondary, w::Size::Sm).clicked() {
                    local::open_folder(&pfx);
                }
            });
        }
    }

    fn tab_updates(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx, app: AppId, installed: Option<&InstalledGame>, owned: Option<&OwnedApp>) {
        let branch = self.branch_for(app, installed);
        if let Some(g) = installed {
            let (build, _) = local::manage::installed_build(g);
            let latest = owned.and_then(|o| o.branches.iter().find(|b| b.name == branch)).map(|b| (b.build_id, b.updated));
            let update = self.needs_update(ctx, g);
            w::panel(t).show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::Grid::new("upd-grid").num_columns(2).spacing(vec2(24.0, 6.0)).show(ui, |ui| {
                    ui.label(w::caption_text(&t, t!("INSTALLED BUILD")));
                    ui.label(w::text(if build == 0 { "—".into() } else { build.to_string() }, 13.5, t.text));
                    ui.end_row();
                    if let Some((b, when)) = latest {
                        ui.label(w::caption_text(&t, t!("LATEST BUILD")));
                        ui.label(w::text(format!("{b}  ·  {}", super::news::date(when)), 13.5, t.text));
                        ui.end_row();
                    }
                    ui.label(w::caption_text(&t, t!("LAST UPDATED")));
                    ui.label(w::text(g.last_updated.map(super::news::date).unwrap_or_else(|| "—".into()), 13.5, t.text));
                    ui.end_row();
                });
                ui.add_space(8.0);
                if update {
                    ui.label(w::text(format!("{}  {}", icons::DOWNLOAD, t!("An update is available.")), 14.0, t.away));
                    if w::button(ui, t, Some(icons::DOWNLOAD), t!("Update now"), w::Kind::Primary, w::Size::Sm).clicked() {
                        self.queue_install(ctx, app, Some(g.library.clone()));
                    }
                } else if let Some(why) = Self::branch_refusal(ctx, app, &branch) {
                    ui.label(w::text(format!("{}  {why}", icons::WARNING), 14.0, t.away));
                } else if latest.is_some() {
                    ui.label(w::text(format!("{}  {}", icons::CHECK, t!("Up to date")), 14.0, t.play));
                }
            });
            ui.add_space(12.0);
        }
        let s = self.settings_mut(app);
        section(ui, t, t!("Automatic updates"), t!("When this game should be updated."), |ui| {
            let opts = [(0u8, t!("Always keep this game updated")), (1, t!("Only update when I launch it")), (2, t!("High priority: update before other games"))];
            for (v, l) in opts {
                w::radio_value(ui, t, &mut s.auto_update, v, l);
            }
        });
        section(ui, t, t!("Background downloads"), t!("Whether updates for this game may download while you play something else."), |ui| {
            let opts = [(0u8, t!("Use the global setting")), (1, t!("Always allow")), (2, t!("Never allow"))];
            for (v, l) in opts {
                w::radio_value(ui, t, &mut s.background, v, l);
            }
        });
    }

    fn tab_files(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx, app: AppId, installed: Option<&InstalledGame>) {
        // Being downloaded: its folder already exists, so it can be opened.
        match super::setup_state(ctx, app, installed.is_some()) {
            super::Setup::Downloading(d) => {
                w::panel(t).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let pct = d.disk_done as f64 * 100.0 / d.disk_total.max(1) as f64;
                    let label = if d.paused { t!("Download paused at {pct}%", pct = format!("{pct:.0}")) } else { t!("Installing… {pct}%", pct = format!("{pct:.0}")) };
                    ui.label(w::text_semibold(label, 15.0, t.accent));
                    ui.label(w::text(format!("{} / {}", ui::bytes(d.disk_done), ui::bytes(d.disk_total)), 12.5, t.text_dim));
                    w::progress(ui, t, (pct / 100.0) as f32, ui.available_width());
                    if let Some(dir) = &d.install_dir {
                        ui.add_space(6.0);
                        let path = dir.display().to_string();
                        ui.add(egui::Label::new(w::text(&path, 12.5, t.text_dim).monospace()).truncate()).on_hover_text(&path);
                    }
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                        if let Some(dir) = d.install_dir.as_ref().filter(|p| p.exists()) {
                            if w::button(ui, t, Some(icons::FOLDER), t!("Browse…"), w::Kind::Secondary, w::Size::Sm).clicked() {
                                local::open_folder(dir);
                            }
                        }
                        let (icon, label, cmd) = if d.paused {
                            (icons::PLAY, t!("Resume download"), Command::ResumeDownload { app_id: app })
                        } else {
                            ("\u{E39E}", t!("Pause download"), Command::PauseDownload { app_id: app })
                        };
                        if w::button(ui, t, Some(icon), label, w::Kind::Secondary, w::Size::Sm).clicked() {
                            ctx.send(cmd);
                        }
                        if w::button(ui, t, Some(icons::X), t!("Cancel download"), w::Kind::Ghost, w::Size::Sm).clicked() {
                            ctx.send(Command::CancelDownload { app_id: app });
                        }
                    });
                });
                return;
            }
            super::Setup::Queued if installed.is_none() => {
                ui.label(w::text(t!("Waiting in the download queue."), 14.0, t.accent));
                if w::button(ui, t, Some(icons::X), t!("Remove from download queue"), w::Kind::Secondary, w::Size::Sm).clicked() {
                    ctx.send(Command::CancelDownload { app_id: app });
                }
                return;
            }
            _ => {}
        }
        let Some(g) = installed else {
            ui.label(w::text(t!("This game isn't installed."), 14.0, t.text_dim));
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                if w::button(ui, t, Some(icons::DOWNLOAD), t!("Install"), w::Kind::Primary, w::Size::Md).clicked() {
                    self.install_dialog = Some(super::InstallDialog::new(app, ctx));
                }
                if w::button(ui, t, Some(icons::RESTORE), t!("Restore game backup…"), w::Kind::Secondary, w::Size::Md).clicked() {
                    let dlg = super::super::storage_ui::StorageDialog::Restore(super::super::storage_ui::RestoreDialog::new(ctx));
                    if let Some(p) = &mut self.props {
                        p.storage_dialog = Some(dlg);
                    }
                }
            });
            if let Some(r) = &ctx.state.restoring {
                ui.add_space(8.0);
                super::super::storage_ui::restore_progress_card(ui, t, ctx, r);
            }
            return;
        };
        let game_name = ctx
            .state
            .app_name(app)
            .map(String::from)
            .unwrap_or_else(|| g.name.clone());
        let op_busy = ctx.state.playing == Some(app)
            || ctx.state.moving.contains_key(&app)
            || ctx.state.backing_up.contains_key(&app)
            || ctx.state.downloads.get(&app).is_some_and(|d| !matches!(d.phase, model::DownloadPhase::Done | model::DownloadPhase::Failed));
        w::panel(t).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(w::text_semibold(t!("Size of installation: {size}", size = ui::bytes(g.size_on_disk)), 15.0, t.text));
            let path = g.install_dir.display().to_string();
            ui.add(egui::Label::new(w::text(&path, 12.5, t.text_dim).monospace()).truncate()).on_hover_text(&path);
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                if w::button(ui, t, Some(icons::FOLDER), t!("Browse…"), w::Kind::Secondary, w::Size::Sm).clicked() {
                    local::open_folder(&g.install_dir);
                }
                #[cfg(not(windows))]
                if let Some(pfx) = local::compat::prefix_dir(&g.install_dir, app) {
                    if w::button(ui, t, Some(icons::FOLDER), t!("Browse Proton prefix"), w::Kind::Secondary, w::Size::Sm).clicked() {
                        local::open_folder(&pfx);
                    }
                }
                if w::button(ui, t, Some(icons::SHIELD), t!("Verify integrity of game files"), w::Kind::Secondary, w::Size::Sm).clicked() {
                    self.start_verify(ctx, g);
                }
                if ui.add_enabled_ui(!op_busy, |ui| w::button(ui, t, Some(icons::DRIVES), t!("Move install folder…"), w::Kind::Secondary, w::Size::Sm)).inner.clicked() {
                    let dlg = super::super::storage_ui::StorageDialog::Move(super::super::storage_ui::MoveDialog::new(g.clone(), game_name.clone(), ctx));
                    if let Some(p) = &mut self.props {
                        p.storage_dialog = Some(dlg);
                    }
                }
                if ui.add_enabled_ui(!op_busy, |ui| w::button(ui, t, Some(icons::PACKAGE), t!("Back up game files…"), w::Kind::Secondary, w::Size::Sm)).inner.clicked() {
                    let dlg = super::super::storage_ui::StorageDialog::Backup(super::super::storage_ui::BackupDialog::new(g.clone(), game_name.clone()));
                    if let Some(p) = &mut self.props {
                        p.storage_dialog = Some(dlg);
                    }
                }
                if w::button(ui, t, Some(icons::DESKTOP), t!("Add desktop shortcut"), w::Kind::Secondary, w::Size::Sm).clicked() {
                    self.add_shortcut(ctx, app, g);
                }
            });
        });
        if let Some(mp) = ctx.state.moving.get(&app) {
            ui.add_space(8.0);
            super::super::storage_ui::move_progress_panel(ui, t, ctx, app, mp);
        }
        if let Some(bp) = ctx.state.backing_up.get(&app) {
            ui.add_space(8.0);
            super::super::storage_ui::backup_progress_panel(ui, t, ctx, app, bp);
        }
        if let Some(d) = ctx.state.downloads.get(&app).filter(|d| d.verifying()) {
            ui.add_space(8.0);
            ui.label(w::text(t!("Verifying files…"), 13.5, t.text_dim));
            w::progress(ui, t, d.fraction(), ui.available_width());
        }
        if let Some(r) = self.reports.get(&app) {
            ui.add_space(10.0);
            let (icon, color) = if r.healthy() { (icons::CHECK, t.play) } else { (icons::WARNING, t.away) };
            ui.label(w::text_semibold(format!("{icon}  {}", t!("Last check: {ok} of {total} files OK", ok = r.ok, total = r.files)), 14.0, color));
            if !r.healthy() && w::button(ui, t, Some(icons::DOWNLOAD), t!("Repair now"), w::Kind::Primary, w::Size::Sm).clicked() {
                self.queue_install(ctx, app, Some(g.library.clone()));
            }
        }
        ui.add_space(14.0);
        if w::button(ui, t, Some(icons::TRASH), t!("Uninstall…"), w::Kind::Danger, w::Size::Sm).clicked() {
            if let Some(p) = &mut self.props {
                p.uninstall_dir = Some(g.install_dir.clone());
            }
        }
    }

    fn tab_betas(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx, app: AppId, installed: Option<&InstalledGame>, owned: Option<&OwnedApp>) {
        let branches = owned.map(|o| o.branches.clone()).unwrap_or_default();
        let installed_branch = installed.map(|g| local::manage::installed_build(g).1).unwrap_or_else(|| "public".into());
        ui.label(w::text(t!("Choose which version of the game to play. Older versions and betas are provided by the developer."), 13.5, t.text_dim));
        ui.add_space(8.0);
        if branches.is_empty() {
            ui.label(w::text(t!("Version information appears once your owned games are loaded from Steam."), 13.5, t.text_faint));
            return;
        }
        let before = self.branch_for(app, installed);
        let mut chosen = before.clone();
        for b in &branches {
            let label = if b.name == "public" { t!("None (default version)").to_string() } else { b.name.clone() };
            let r = w::panel(t).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    w::radio_value(ui, t, &mut chosen, b.name.clone(), w::text_semibold(label, 14.0, t.text));
                    if b.password {
                        w::pill(ui, t!("Needs a code"), t.away, t.away.gamma_multiply(0.15));
                    }
                    if b.name == installed_branch {
                        w::pill(ui, t!("Installed"), t.play, t.play.gamma_multiply(0.15));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(w::text(format!("{} {}  ·  {}", t!("build"), b.build_id, super::news::date(b.updated)), 12.0, t.text_faint));
                    });
                });
                if !b.description.is_empty() {
                    ui.label(w::text(&b.description, 12.5, t.text_dim));
                }
            });
            let _ = r;
            ui.add_space(6.0);
        }
        // Only a choice made here counts as one: just looking at this tab must
        // not pin the version.
        if chosen != before {
            self.set_game_branch(app, chosen.clone());
        }
        let s = self.settings_mut(app);
        ui.add_space(8.0);
        section(ui, t, t!("Private beta code"), t!("Some betas need a code from the developer."), |ui| {
            ui.add(egui::TextEdit::singleline(&mut s.beta_code).desired_width(260.0).margin(vec2(10.0, 8.0))).with_edit_menu();
        });
        // Like Steam: an installed game downloads the other version on
        // request; one that isn't installed just remembers the choice.
        match installed {
            Some(g) if chosen != installed_branch => {
                ui.label(w::text(t!("Switching versions downloads the files for that version."), 13.0, t.away));
                if w::button(ui, t, Some(icons::DOWNLOAD), t!("Switch now"), w::Kind::Primary, w::Size::Sm).clicked() {
                    self.queue_install(ctx, app, Some(g.library.clone()));
                }
            }
            None if chosen != "public" => {
                ui.label(w::text(t!("This version installs when you install the game."), 13.0, t.text_dim));
            }
            _ => {}
        }
    }

    pub(crate) fn set_game_controller(&mut self, app: AppId, choice: u8) {
        self.settings_mut(app).controller = choice;
        client::set_app_controller(app, choice);
    }

    fn tab_controller(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx, app: AppId) {
        let mut choice = self.settings_mut(app).controller;
        section(ui, t, t!("Steam Input"), t!("Override controller handling for this game."), |ui| {
            for (v, l) in [(0u8, t!("Use the default settings")), (1, t!("Enable Steam Input")), (2, t!("Disable Steam Input"))] {
                if w::radio_value(ui, t, &mut choice, v, l).changed() {
                    self.set_game_controller(app, choice);
                }
            }
            ui.add_space(6.0);
            let cfg = client::controller_settings();
            let decision = client::resolve_steam_input(choice, &cfg.families);
            let status = if !decision.enabled && choice == 2 {
                t!("Aurora Steam Input and non-Xbox controller bridging are disabled for this game.").to_string()
            } else if !decision.enabled {
                t!("All controller families are currently turned off in global Controller settings.").to_string()
            } else {
                let mut active = Vec::new();
                if cfg.families.xbox { active.push(t!("Xbox")); }
                if cfg.families.playstation { active.push(t!("PlayStation")); }
                if cfg.families.switch_pro { active.push(t!("Switch Pro")); }
                if cfg.families.generic { active.push(t!("Generic")); }
                t!("Enabled for: {list}", list = active.join(", "))
            };
            ui.add(egui::Label::new(w::text(status, 12.5, t.text_dim)).wrap());
            ui.add_space(6.0);
            if w::button(ui, t, Some(icons::CONTROLLER), t!("Controller Settings…"), w::Kind::Secondary, w::Size::Sm).clicked() {
                ctx.navigate("settings", Some(format!("controller:{app}")));
            }
        });
    }

    fn tab_workshop(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx, app: AppId, installed: Option<&InstalledGame>) {
        let Some(g) = installed else {
            ui.label(w::text(t!("This game isn't installed."), 14.0, t.text_dim));
            return;
        };
        let items = local::manage::workshop_items(g);
        let total: u64 = items.iter().map(|i| i.size).sum();
        ui.horizontal(|ui| {
            ui.label(w::text_semibold(t!("{n} items · {size}", n = items.len(), size = ui::bytes(total)), 15.0, t.text));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if w::button(ui, t, Some(icons::STORE), t!("Browse the Workshop"), w::Kind::Secondary, w::Size::Sm).clicked() {
                    ctx.act(Action::Navigate { page: "workshop".into(), arg: Some(app.to_string()) });
                }
                if w::button(ui, t, Some(icons::DOWNLOAD), t!("Download subscribed items"), w::Kind::Secondary, w::Size::Sm)
                    .on_hover_text(t!("Downloads every item you subscribe to that's missing or out of date. This also happens before the game starts."))
                    .clicked()
                {
                    ctx.send(Command::SyncWorkshop { app_id: app });
                    ctx.toast(t!("Checking your Workshop subscriptions…"));
                }
            });
        });
        ui.add_space(8.0);
        if items.is_empty() {
            ui.label(w::text(t!("You're not subscribed to any Workshop items for this game."), 13.5, t.text_faint));
            return;
        }
        // Titles and previews from Steam (one request for all items).
        let need_fetch = self.props.as_ref().is_some_and(|p| p.workshop.is_none());
        if need_fetch {
            let slot = Arc::new(Mutex::new(None));
            if let (Some(rt), Some(ectx)) = (&self.rt, &self.egui) {
                let ids: Vec<u64> = items.iter().map(|i| i.id).collect();
                let (out, ectx) = (slot.clone(), ectx.clone());
                rt.spawn(async move {
                    let r = store::StoreClient::default().workshop_details(&ids).await.unwrap_or_default();
                    *out.lock().unwrap() = Some(r);
                    ectx.request_repaint();
                });
            }
            if let Some(p) = &mut self.props {
                p.workshop = Some(slot);
            }
        }
        let remote = self.props.as_ref().and_then(|p| p.workshop.as_ref()).and_then(|s| s.lock().unwrap().clone()).unwrap_or_default();
        let Some(props) = self.props.as_mut() else { return };
        let title_of = |id: u64| remote.iter().find(|r| r.id == id).map(|r| r.title.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| format!("#{id}"));

        // Toolbar: search, sort, select mode.
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            w::search(ui, t, &mut props.ws_search, &t!("Search your items"), 220.0);
            w::segmented(ui, t, &mut props.ws_sort, &[(WsSort::Updated, &t!("Recently updated")), (WsSort::Name, &t!("Name")), (WsSort::Size, &t!("Size"))]);
            w::segmented(ui, t, &mut props.ws_size, &[(0u8, &t!("Any size")), (1, &t!("Under 100 MB")), (2, &t!("100 MB – 1 GB")), (3, &t!("Over 1 GB"))]);
            let label = if props.ws_selecting { t!("Done") } else { t!("Select") };
            if w::toggle_chip(ui, t, label, &mut props.ws_selecting).changed() && !props.ws_selecting {
                props.ws_selected.clear();
            }
        });
        let q = props.ws_search.trim().to_lowercase();
        const MB: u64 = 1024 * 1024;
        let size_ok = |n: u64| match props.ws_size {
            1 => n < 100 * MB,
            2 => (100 * MB..1024 * MB).contains(&n),
            3 => n >= 1024 * MB,
            _ => true,
        };
        let mut shown: Vec<&local::manage::WorkshopItem> = items
            .iter()
            .filter(|i| size_ok(i.size))
            .filter(|i| q.is_empty() || title_of(i.id).to_lowercase().contains(&q) || i.id.to_string().contains(&q))
            .collect();
        match props.ws_sort {
            WsSort::Updated => shown.sort_by_key(|i| std::cmp::Reverse(i.updated)),
            WsSort::Name => shown.sort_by_key(|i| title_of(i.id).to_lowercase()),
            WsSort::Size => shown.sort_by_key(|i| std::cmp::Reverse(i.size)),
        }
        // Batch bar.
        if props.ws_selecting {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let all = !shown.is_empty() && shown.iter().all(|i| props.ws_selected.contains(&i.id));
                let mut pick_all = all;
                if w::check(ui, t, &mut pick_all, t!("Select all")).changed() {
                    if pick_all {
                        props.ws_selected.extend(shown.iter().map(|i| i.id));
                    } else {
                        props.ws_selected.clear();
                    }
                }
                let n = props.ws_selected.len();
                let size: u64 = items.iter().filter(|i| props.ws_selected.contains(&i.id)).map(|i| i.size).sum();
                ui.label(w::text(t!("{n} selected · {size}", n = n, size = ui::bytes(size)), 13.0, t.text_dim));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_enabled_ui(n > 0, |ui| {
                        if w::button(ui, t, Some(icons::TRASH), &t!("Unsubscribe selected ({n})", n = n), w::Kind::Danger, w::Size::Sm).clicked() {
                            props.ws_confirm = true;
                        }
                    });
                });
            });
        }
        ui.add_space(8.0);
        let mut removed: Vec<u64> = Vec::new();
        for item in &shown {
            let info = remote.iter().find(|r| r.id == item.id);
            let picked = props.ws_selected.contains(&item.id);
            let frame = w::panel(t).stroke(egui::Stroke::new(1.0, if picked { t.accent } else { t.border }));
            let resp = frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if props.ws_selecting {
                        let mut on = picked;
                        if w::check(ui, t, &mut on, "").changed() {
                            if on {
                                props.ws_selected.insert(item.id);
                            } else {
                                props.ws_selected.remove(&item.id);
                            }
                        }
                    }
                    let (r, _) = ui.allocate_exact_size(vec2(64.0, 64.0), Sense::hover());
                    match info.and_then(|i| i.preview.as_deref()) {
                        Some(u) => w::image_or_skeleton(ui, t, r, u, t.corner_small()),
                        None => w::placeholder(ui, t, r, "", t.corner_small()),
                    }
                    ui.vertical(|ui| {
                        ui.add(egui::Label::new(w::text_semibold(title_of(item.id), 14.0, t.text)).truncate());
                        ui.label(w::text(format!("{}  ·  {}", ui::bytes(item.size), t!("updated {when}", when = super::news::date(item.updated))), 12.5, t.text_faint));
                    });
                    if !props.ws_selecting {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if w::button(ui, t, Some(icons::TRASH), t!("Unsubscribe"), w::Kind::Danger, w::Size::Sm).on_hover_text(t!("Remove it from this game and delete its files")).clicked() {
                                ctx.send(Command::UnsubscribeWorkshop { app_id: app, file_id: item.id });
                                let _ = local::manage::delete_workshop_files(item);
                                removed.push(item.id);
                            }
                            if w::icon_button(ui, t, icons::FOLDER, t!("Open folder"), false, 0).clicked() {
                                local::open_folder(&item.folder);
                            }
                            if w::icon_button(ui, t, icons::CUBE, t!("Workshop page"), false, 0).clicked() {
                                ctx.navigate("workshop_item", Some(item.id.to_string()));
                            }
                        });
                    }
                });
            });
            // In select mode the whole row toggles.
            if props.ws_selecting && resp.response.interact(Sense::click()).clicked() {
                if !props.ws_selected.remove(&item.id) {
                    props.ws_selected.insert(item.id);
                }
            }
            ui.add_space(6.0);
        }
        if shown.is_empty() {
            ui.label(w::text(t!("No items match your search."), 13.0, t.text_faint));
        }
        // Confirm batch unsubscribe.
        if props.ws_confirm {
            let n = props.ws_selected.len();
            let mut go = false;
            let mut cancel = false;
            ui::widgets::modal(ui.ctx(), egui::Id::unique(("ws-confirm", app))).show(ui.ctx(), |ui| {
                ui.set_width(380.0);
                ui.label(w::text_bold(t!("Unsubscribe from {n} items?", n = n), 17.0, t.text));
                ui.add(egui::Label::new(w::text(t!("They'll be removed from this game and their files deleted. You can subscribe again later from the Workshop."), 13.0, t.text_dim)).wrap());
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if w::button(ui, t, Some(icons::TRASH), t!("Unsubscribe"), w::Kind::Danger, w::Size::Md).clicked() {
                        go = true;
                    }
                    if w::button(ui, t, None, t!("Cancel"), w::Kind::Ghost, w::Size::Md).clicked() {
                        cancel = true;
                    }
                });
            });
            if go {
                for item in items.iter().filter(|i| props.ws_selected.contains(&i.id)) {
                    ctx.send(Command::UnsubscribeWorkshop { app_id: app, file_id: item.id });
                    let _ = local::manage::delete_workshop_files(item);
                    removed.push(item.id);
                }
                props.ws_selected.clear();
                props.ws_selecting = false;
            }
            if go || cancel {
                props.ws_confirm = false;
            }
        }
        match removed.len() {
            0 => {}
            1 => ctx.toast(t!("Unsubscribed from item {id}", id = removed[0])),
            n => ctx.toast(t!("Unsubscribed from {n} items", n = n)),
        }
    }

    fn tab_privacy(&mut self, ui: &mut Ui, t: &Theme, ctx: &mut Ctx, app: AppId) {
        let mut hidden = self.hidden.contains(&app);
        section(ui, t, t!("Hide in library"), t!("Hidden games only show when you turn on “Show hidden games”."), |ui| {
            if ui.add(crate::builtin::settings::toggle(&mut hidden)).changed() {
                if hidden {
                    self.hidden.insert(app);
                } else {
                    self.hidden.remove(&app);
                }
            }
        });
        let confirmed = ctx.state.private_apps.as_ref().is_some_and(|p| p.contains(&app));
        let marks = self.account.and_then(|a| self.private_marks.get(&a));
        let waiting = !confirmed && marks.is_some_and(|m| m.waiting.contains(&app));
        let local = !confirmed && marks.is_some_and(|m| m.local.contains(&app));
        let changing = self.private_changing.get(&app).copied();
        let mut private = changing.unwrap_or(waiting || local || confirmed);
        // Steam keeps the list, so taking a game off it needs a connection.
        let enabled = changing.is_none() && (ctx.state.online() || !confirmed);
        section(ui, t, t!("Mark as private"), t!("Friends don't see you play this game or that you own it. This is Steam's own setting, so it applies to your account everywhere."), |ui| {
            let mut changed = ui.add_enabled_ui(enabled, |ui| ui.add(crate::builtin::settings::toggle(&mut private)).changed()).inner;
            let note = if changing.is_some() {
                None
            } else if waiting {
                Some(t!("Steam hasn't confirmed this yet. Until it does, Aurora doesn't tell Steam that you're playing and keeps your achievements on this PC."))
            } else if local {
                Some(t!("This mark is from an older version of Aurora and Steam doesn't know about it. Aurora doesn't tell Steam that you're playing, but friends still see that you own the game and what you achieve in it, and it can't start through Steam."))
            } else if confirmed && !ctx.state.online() {
                Some(t!("You can turn this off once you're online."))
            } else if ctx.state.private_apps.is_none() {
                Some(t!("Aurora doesn't have your private games from Steam yet, so the game may already be one of them."))
            } else {
                None
            };
            if let Some(note) = note {
                ui.add(egui::Label::new(w::text(note, 12.5, t.text_faint)).wrap());
            }
            if local && changing.is_none() {
                ui.add_space(4.0);
                if w::button(ui, t, None, t!("Mark it on Steam"), w::Kind::Secondary, w::Size::Sm).clicked() {
                    (private, changed) = (true, true);
                }
            }
            if changed {
                self.set_private(ctx, app, private);
            }
        });
    }

    pub(super) fn set_private(&mut self, ctx: &mut Ctx, app: AppId, private: bool) {
        let Some(steam_id) = self.account else { return };
        let marks = self.private_marks.entry(steam_id).or_default();
        marks.local.remove(&app);
        if private {
            marks.waiting.insert(app);
        } else {
            marks.waiting.remove(&app);
        }
        client::set_private_marks(self.private_marks.clone());
        if ctx.state.online() {
            self.private_changing.insert(app, private);
        }
        ctx.send(Command::SetAppPrivate { steam_id, app_id: app, private });
    }

    /// Marks from rc15 or older, saved without saying whose they are, are
    /// `account`'s. They aren't sent to Steam: the switch only hid what you
    /// play back then, and didn't change the account.
    pub(super) fn claim_private_marks(&mut self, account: u64) {
        let old: Vec<AppId> = self.games.iter_mut().filter_map(|(id, s)| std::mem::take(&mut s.private).then_some(*id)).collect();
        if !old.is_empty() {
            let marks = self.private_marks.entry(account).or_default();
            marks.local.extend(old.into_iter().filter(|id| !marks.waiting.contains(id)));
            client::set_private_marks(self.private_marks.clone());
        }
    }

    /// Steam sent an account's private games: those no longer need the mark
    /// kept here, so turning one off in Steam later isn't undone by Aurora.
    pub(super) fn private_apps_arrived(&mut self, account: u64, list: &std::collections::BTreeSet<AppId>) {
        self.private_changing.clear();
        if let Some(marks) = self.private_marks.get_mut(&account) {
            marks.waiting.retain(|id| !list.contains(id));
            marks.local.retain(|id| !list.contains(id));
        }
        client::set_private_marks(self.private_marks.clone());
    }

    fn tab_custom(&mut self, ui: &mut Ui, t: &Theme, app: AppId, non_steam: bool) {
        let capsule_body = if non_steam { t!("Shown in Big Picture. Best at 600 × 900.") } else { t!("Shown in the library grid and collections. Best at 600 × 900.") };
        for (kind, title, body, size) in [
            ("capsule", t!("Capsule"), capsule_body, vec2(100.0, 150.0)),
            ("hero", t!("Background"), t!("Shown at the top of the game's page. Best at 3840 × 1240."), vec2(220.0, 71.0)),
            ("logo", t!("Logo"), t!("Shown over the background. Transparent PNG works best."), vec2(220.0, 80.0)),
        ] {
            w::panel(t).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let url = match kind {
                        // Steam's servers have no art for it.
                        _ if non_steam => custom_art(app, kind).unwrap_or_default(),
                        "capsule" => capsule(app),
                        "hero" => hero(app),
                        _ => logo(app),
                    };
                    let (r, _) = ui.allocate_exact_size(size, Sense::hover());
                    if !w::paint_cover(ui, r, &url, t.corner_small()) {
                        w::placeholder(ui, t, r, "", t.corner_small());
                    }
                    ui.vertical(|ui| {
                        ui.label(w::text_semibold(title, 15.0, t.text));
                        ui.add(egui::Label::new(w::text(body, 12.5, t.text_dim)).wrap());
                        ui.horizontal(|ui| {
                            if w::button(ui, t, Some(icons::IMAGE), t!("Change"), w::Kind::Secondary, w::Size::Sm).clicked() {
                                if let Some(src) = rfd::FileDialog::new().add_filter("Images", &["png", "jpg", "jpeg", "webp"]).pick_file() {
                                    let ctx_clone = ui.ctx().clone();
                                    let kind = kind.to_string();
                                    std::thread::spawn(move || {
                                        if install_custom_art(&src, app, &kind).is_ok() {
                                            invalidate_custom_art(app, &kind);
                                            ctx_clone.forget_all_images();
                                            ctx_clone.request_repaint();
                                        }
                                    });
                                }
                            }
                            let has_custom = custom_art(app, kind).is_some();
                            if ui.add_enabled_ui(has_custom, |ui| w::button(ui, t, None, t!("Reset"), w::Kind::Ghost, w::Size::Sm)).inner.clicked() {
                                let ctx_clone = ui.ctx().clone();
                                let kind = kind.to_string();
                                std::thread::spawn(move || {
                                    reset_custom_art(app, &kind);
                                    invalidate_custom_art(app, &kind);
                                    ctx_clone.forget_all_images();
                                    ctx_clone.request_repaint();
                                });
                            }
                        });
                    });
                });
            });
            ui.add_space(8.0);
        }
    }
}

/// Title + description + control block used throughout Properties.
fn section(ui: &mut Ui, t: &Theme, title: &str, body: &str, add: impl FnOnce(&mut Ui)) {
    w::panel(t).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(w::text_semibold(title, 15.0, t.text));
        ui.label(w::text(body, 12.5, t.text_dim));
        ui.add_space(6.0);
        add(ui);
    });
    ui.add_space(8.0);
}

const MAX_CUSTOM_ART_BYTES: u64 = 16 * 1024 * 1024;
static CUSTOM_ART_LOCK: std::sync::LazyLock<Mutex<()>> = std::sync::LazyLock::new(|| Mutex::new(()));

fn allowed_art_ext_from_magic(header: &[u8]) -> Option<&'static str> {
    if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if header.starts_with(b"\xff\xd8\xff") {
        Some("jpg")
    } else if header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

fn ensure_real_custom_art_dir(app: AppId) -> Result<std::path::PathBuf, String> {
    let base = client::store::config_dir().join("custom-art");
    std::fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let base_meta = std::fs::symlink_metadata(&base).map_err(|e| e.to_string())?;
    if base_meta.file_type().is_symlink() || !base_meta.is_dir() {
        return Err("custom-art directory is not a real directory".into());
    }
    let dir = base.join(app.to_string());
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dir_meta = std::fs::symlink_metadata(&dir).map_err(|e| e.to_string())?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err("custom-art app directory is not a real directory".into());
    }
    Ok(dir)
}

/// Forget all the art picked for a game.
pub(super) fn reset_all_custom_art(app: AppId) {
    for kind in ["capsule", "hero", "logo"] {
        reset_custom_art(app, kind);
        invalidate_custom_art(app, kind);
    }
}

fn reset_custom_art(app: AppId, kind: &str) {
    if !matches!(kind, "capsule" | "hero" | "logo") {
        return;
    }
    let _guard = CUSTOM_ART_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = client::store::config_dir().join("custom-art").join(app.to_string());
    if !std::fs::symlink_metadata(&dir).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
        return;
    }
    for ext in ["png", "jpg", "jpeg", "webp"] {
        let p = dir.join(format!("{kind}.{ext}"));
        if std::fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file()) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Validate and copy a user-selected custom art image into Aurora's config
/// directory: allowlists image extension & magic bytes, refuses symlinks and
/// files larger than 16 MiB, stages via exclusive unique temp files, serializes
/// against concurrent Change/Reset, and preserves old art until rename succeeds.
fn install_custom_art(src: &std::path::Path, app: AppId, kind: &str) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    if !matches!(kind, "capsule" | "hero" | "logo") {
        return Err("invalid custom art kind".into());
    }
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg" | "webp"))
        .ok_or_else(|| "unsupported custom art extension".to_string())?;
    let pre = std::fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    if pre.file_type().is_symlink() || !pre.is_file() {
        return Err("custom art source must be a regular file".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if (pre.file_attributes() & 0x0400) != 0 {
            return Err("custom art source must not be a reparse point".into());
        }
    }
    if pre.len() > MAX_CUSTOM_ART_BYTES {
        return Err("custom art exceeds 16 MiB limit".into());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x0020_0000);
    }
    let file = opts.open(src).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_CUSTOM_ART_BYTES {
        return Err("custom art must be a regular file <= 16 MiB".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CUSTOM_ART_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_CUSTOM_ART_BYTES {
        return Err("custom art exceeds 16 MiB limit".into());
    }
    let magic_ext = allowed_art_ext_from_magic(&bytes).ok_or_else(|| "custom art must be a valid PNG, JPEG, or WebP image".to_string())?;
    let canonical_ext = if ext == "jpeg" && magic_ext == "jpg" { "jpg" } else { magic_ext };

    let _guard = CUSTOM_ART_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = ensure_real_custom_art_dir(app)?;
    let pid = std::process::id();
    let (tmp, mut out) = loop {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".{kind}.{pid}.{seq}.tmp"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    };
    if let Err(e) = out.write_all(&bytes) {
        drop(out);
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    drop(out);

    let final_path = dir.join(format!("{kind}.{canonical_ext}"));
    if let Ok(m) = std::fs::symlink_metadata(&final_path) {
        if m.file_type().is_symlink() {
            let _ = std::fs::remove_file(&tmp);
            return Err("refusing to overwrite symlinked custom art file".into());
        }
    }
    if let Err(e) = std::fs::rename(&tmp, &final_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    // Only remove previous alternate extensions after the new file is safely in place.
    for old_ext in ["png", "jpg", "jpeg", "webp"] {
        if old_ext == canonical_ext {
            continue;
        }
        let p = dir.join(format!("{kind}.{old_ext}"));
        if std::fs::symlink_metadata(&p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file()) {
            let _ = std::fs::remove_file(p);
        }
    }
    Ok(())
}

#[cfg(test)]
mod private_tests {
    use super::*;
    use extensions::Extension as _;

    fn rig(state: &client::State, tx: tokio::sync::mpsc::UnboundedSender<Command>, run: impl FnOnce(&mut Ctx)) {
        let (client, local, theme) = (client::Client::from_sender(tx), local::LocalState::default(), Theme::default());
        let (mut registry, mut actions) = (extensions::Registry::default(), Vec::new());
        run(&mut Ctx::new(state, &local, &theme, 1.0, &client, &mut registry, &mut actions));
    }

    /// Sign in, as the app does it: the state first, then the library.
    fn sign_in(lib: &mut Library, steam_id: u64, account: &str) -> client::State {
        let mut state = client::State::default();
        let event = client::Event::LoggedIn { steam_id, account: account.into() };
        state.apply(&client::Event::Link(client::Link::Online));
        state.apply(&event);
        rig(&state, tokio::sync::mpsc::unbounded_channel().0, |ctx| lib.on_event(&event, ctx));
        state
    }

    fn restart(lib: &Library) -> Library {
        let mut again = Library::default();
        again.load(&lib.save().unwrap());
        again
    }

    #[test]
    fn a_private_mark_belongs_to_its_account() {
        let mut lib = Library::default();
        let state = sign_in(&mut lib, 20, "alice");
        let (tx, mut commands) = tokio::sync::mpsc::unbounded_channel();
        rig(&state, tx, |ctx| {
            lib.set_private(ctx, 730, true);
            lib.set_private(ctx, 440, true);
        });
        assert!(matches!(commands.try_recv(), Ok(Command::SetAppPrivate { steam_id: 20, app_id: 730, private: true })));

        // Bob signs in first after a restart, and has the game on his list.
        let mut lib = restart(&lib);
        sign_in(&mut lib, 30, "bob");
        lib.private_apps_arrived(30, &[730, 440].into());
        assert!(lib.private_marks.get(&30).is_none_or(|m| *m == Default::default()));
        assert_eq!(lib.private_marks[&20].waiting, [440, 730].into());
        let state = sign_in(&mut lib, 30, "bob");
        rig(&state, tokio::sync::mpsc::unbounded_channel().0, |ctx| lib.set_private(ctx, 570, true));

        // Back to Alice: Steam has one of hers, the other still waits.
        let mut lib = restart(&lib);
        sign_in(&mut lib, 20, "alice");
        lib.private_apps_arrived(20, &[730, 570].into());
        assert_eq!(lib.private_marks[&20].waiting, [440].into());
        assert_eq!(lib.private_marks[&30].waiting, [570].into(), "Bob's is still his");
        assert!(lib.private_changing.is_empty());
    }

    #[test]
    fn marks_from_rc15_stay_local_until_the_switch_is_used() {
        // Whoever the lists belong to, whoever signs in first.
        let mut lib = Library::default();
        lib.load(r#"{"games":{"730":{"private":true,"notes":"n"}},"collections_base":[20,{}]}"#);
        sign_in(&mut lib, 30, "bob");
        let mut lib = restart(&lib);
        assert_eq!(lib.private_marks, [(20, client::PrivateMarks { waiting: Default::default(), local: [730].into() })].into());
        assert_eq!(lib.games[&730].notes, "n");

        // No owner known: the first real account, not the demo.
        let mut lib2 = Library::default();
        lib2.load(r#"{"games":{"730":{"private":true}}}"#);
        sign_in(&mut lib2, 1, "demo");
        assert!(lib2.private_marks.is_empty());
        let mut lib2 = restart(&lib2);
        sign_in(&mut lib2, 30, "bob");
        sign_in(&mut lib2, 20, "alice");
        assert_eq!(lib2.private_marks.keys().collect::<Vec<_>>(), [&30]);
        assert_eq!(lib2.private_marks[&30].local, [730].into());

        // Using the switch: on makes it Steam's, off drops it.
        let state = sign_in(&mut lib, 20, "alice");
        rig(&state, tokio::sync::mpsc::unbounded_channel().0, |ctx| {
            lib.set_private(ctx, 730, true);
            assert_eq!(lib.private_marks[&20], client::PrivateMarks { waiting: [730].into(), local: Default::default() });
            lib.set_private(ctx, 730, false);
            assert_eq!(lib.private_marks[&20], Default::default());
        });
    }

    #[test]
    fn damaged_private_marks_cost_only_themselves() {
        let mut lib = Library::default();
        lib.load(r#"{"private_marks":{"20":{"waiting":[730,"?"],"local":[440]},"30":{"waiting":7,"local":[570]}},"favorites":[1]}"#);
        assert_eq!(lib.private_marks[&20], client::PrivateMarks { waiting: [730].into(), local: [440].into() });
        assert_eq!(lib.private_marks[&30].local, [570].into());
        assert_eq!(lib.favorites, [1].into());
    }

    /// Every state of the switch leaves a way on, and says what it means.
    #[test]
    fn the_private_switch_works_in_every_state() {
        let egui = egui::Context::default();
        let theme = Theme::default();
        let (waits, local_only) = ("hasn't confirmed", "older version");
        for (list, marks, online, usable, note) in [
            (Some(vec![]), None, true, true, None),
            (Some(vec![730]), None, true, true, None),
            (Some(vec![730]), None, false, false, Some("once you're online")),
            (None, None, false, true, Some("doesn't have your private games")),
            (Some(vec![]), Some(false), true, true, Some(waits)),
            (Some(vec![]), Some(true), true, true, Some(local_only)),
            (None, Some(true), false, true, Some(local_only)),
        ] {
            let case = format!("{list:?} {marks:?} {online}");
            let mut lib = Library::default();
            let mut state = sign_in(&mut lib, 20, "alice");
            state.apply(&client::Event::Link(if online { client::Link::Online } else { client::Link::Offline }));
            if let Some(list) = list {
                state.apply(&client::Event::PrivateApps { steam_id: 20, apps: list.into_iter().collect() });
            }
            if let Some(local) = marks {
                let m = lib.private_marks.entry(20).or_default();
                if local { &mut m.local } else { &mut m.waiting }.insert(730);
            }
            let (tx, mut commands) = tokio::sync::mpsc::unbounded_channel();
            rig(&state, tx, |ctx| {
                let mut texts = Vec::new();
                let mut switch = None;
                // Draw, find the second switch, then click it.
                for step in 0..4 {
                    let mut input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(700.0, 600.0))), ..Default::default() };
                    if let (Some(pos), true) = (switch, step > 0) {
                        input.events.push(egui::Event::PointerMoved(pos));
                        if step > 1 {
                            input.events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: step == 2, modifiers: Default::default() });
                        }
                    }
                    let mut out = egui.run_ui(input, |ui| lib.tab_privacy(ui, &theme, ctx, 730));
                    if step == 0 {
                        for s in &out.shapes {
                            collect(&s.shape, &mut texts);
                        }
                        let (_, body) = texts.iter().find(|(t, _)| t.contains("Steam's own setting")).expect("the text over the switch");
                        switch = Some(egui::pos2(body.left() + 8.0, body.bottom() + 6.0 + ui_spacing(&egui) + 10.0));
                    }
                    out.textures_delta.clear();
                }
                let all = texts.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join(" ").replace('\n', " ");
                match note {
                    Some(n) => assert!(all.contains(n), "{case}: {all}"),
                    None => assert!(![waits, local_only, "once you're online", "doesn't have"].iter().any(|n| all.contains(n)), "{case}: {all}"),
                }
            });
            assert_eq!(matches!(commands.try_recv(), Ok(Command::SetAppPrivate { steam_id: 20, app_id: 730, .. })), usable, "{case}");
        }
    }

    fn ui_spacing(ctx: &egui::Context) -> f32 {
        ctx.global_style().spacing.item_spacing.y
    }

    fn collect(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
        match shape {
            egui::Shape::Text(t) => out.push((t.galley.text().to_string(), t.visual_bounding_rect())),
            egui::Shape::Vec(v) => v.iter().for_each(|s| collect(s, out)),
            _ => {}
        }
    }
}
