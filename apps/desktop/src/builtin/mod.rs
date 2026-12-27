//! Built-in extensions. Every page in the app lives here and uses the same
//! public API as third-party extensions. To add your own, write a type that
//! implements `extensions::Extension` and register it below. For scripts that
//! users install themselves, see the `plugins` crate.

pub mod community;
pub mod community_home;
mod chat_image_picker;
pub mod chat_render;
pub mod group_chat;
pub(crate) mod downloads;
pub mod hub;
pub mod inventory;
pub mod library;
mod plugins;
mod screenshots;
mod servers;
mod support;
pub(crate) mod profile;
mod reviews;
pub mod settings;
mod settings_account;
mod settings_controller;
mod storage_ui;
pub mod store;
mod workshop;

use extensions::Registry;

pub fn registry(
    rt: tokio::runtime::Handle,
    ctx: egui::Context,
    flags: settings::SharedFlags,
    themes: crate::app::SharedThemeManager,
    library_layout: crate::app::SharedLibraryLayout,
) -> Registry {
    let mut r = Registry::default();
    r.register(store::Store::new(rt.clone(), ctx.clone()));
    r.register(library::Library::new(rt.clone(), ctx.clone(), flags.clone(), library_layout));
    r.register(community_home::CommunityHome::new(rt.clone(), ctx.clone()));
    r.register(community::Community::default());
    r.register(profile::Profile::new(flags.clone()));
    r.register(downloads::Downloads::new(flags.clone()));
    r.register(workshop::Workshop::default());
    r.register(hub::Hub::default());
    r.register(inventory::Inventory::default());
    r.register(screenshots::Screenshots::new(rt.clone(), ctx.clone()));
    r.register(servers::Servers::default());
    r.register(support::Support::default());
    r.register(plugins::Plugins::new());
    r.register(settings::Settings::new(flags, themes));
    r
}

/// One row of the library: owned and/or installed.
pub struct Entry<'a> {
    pub app_id: model::AppId,
    pub name: &'a str,
    pub installed: Option<&'a model::InstalledGame>,
    pub owned: Option<&'a model::OwnedApp>,
}

/// Merge owned apps (from Steam) with games found on disk.
pub fn entries<'a>(state: &'a client::State, local: &'a local::LocalState) -> Vec<Entry<'a>> {
    let mut installed: std::collections::HashMap<_, _> = local.games.iter().map(|g| (g.app_id, g)).collect();
    let mut out = Vec::with_capacity(state.apps.as_ref().map_or(0, |apps| apps.len()) + installed.len());
    if let Some(apps) = &state.apps {
        for a in apps.values().filter(|a| !a.is_dlc()) {
            out.push(Entry { app_id: a.app_id, name: &a.name, installed: installed.remove(&a.app_id), owned: Some(a) });
        }
    }
    for g in &local.games {
        if installed.remove(&g.app_id).is_some() {
            out.push(Entry { app_id: g.app_id, name: &g.name, installed: Some(g), owned: None });
        }
    }
    out
}

/// The games whose page data (store details, news…) is kept in memory: the
/// most recently shown ones. Older games' data is dropped; it comes back
/// from the disk cache (`store::disk`) when the game is shown again.
pub(crate) struct RecentApps {
    order: std::collections::VecDeque<model::AppId>,
    cap: usize,
}

impl Default for RecentApps {
    fn default() -> Self {
        Self::new(16)
    }
}

impl RecentApps {
    /// `cap` must be above the number of games one screen shows at once.
    pub fn new(cap: usize) -> Self {
        Self { order: Default::default(), cap }
    }

    /// Mark `id` as just shown; returns the game to forget, if any.
    pub fn touch(&mut self, id: model::AppId) -> Option<model::AppId> {
        if self.order.back() == Some(&id) {
            return None;
        }
        self.order.retain(|x| *x != id);
        self.order.push_back(id);
        if self.order.len() > self.cap { self.order.pop_front() } else { None }
    }

    pub fn clear(&mut self) {
        self.order.clear();
    }
}

/// Draws extension pages without a window, for tests.
#[cfg(test)]
pub(crate) mod test_rig {
    use client::{Command, Event, State};
    use extensions::{Ctx, Extension};

    pub(crate) struct Rig {
        pub state: State,
        pub egui: egui::Context,
        pub actions: Vec<extensions::Action>,
        local: local::LocalState,
        theme: ui::Theme,
        client: client::Client,
        commands: tokio::sync::mpsc::UnboundedReceiver<Command>,
        registry: extensions::Registry,
        /// Texts of the last frame, where they are, and whether any of it is cut off.
        texts: Vec<(String, egui::Rect, bool)>,
        pub width: f32,
    }

    impl Rig {
        pub fn new(steam_id: u64) -> Self {
            let egui = egui::Context::default();
            ui::install_fonts(&egui);
            let (tx, commands) = tokio::sync::mpsc::unbounded_channel();
            Self {
                state: State { steam_id, ..Default::default() },
                egui,
                actions: Vec::new(),
                local: Default::default(),
                theme: Default::default(),
                client: client::Client::from_sender(tx),
                commands,
                registry: Default::default(),
                texts: Vec::new(),
                width: 1600.0,
            }
        }

        /// One event as the app handles it: the state first, then the page.
        pub fn event(&mut self, page: &mut dyn Extension, e: Event) {
            self.state.apply(&e);
            page.on_event(&e, &mut Ctx::new(&self.state, &self.local, &self.theme, 1.0, &self.client, &mut self.registry, &mut self.actions));
        }

        pub fn frame(&mut self, draw: impl FnMut(&mut egui::Ui, &mut Ctx)) {
            self.input(vec![], draw);
        }

        pub fn input(&mut self, events: Vec<egui::Event>, mut draw: impl FnMut(&mut egui::Ui, &mut Ctx)) {
            let raw = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(self.width, 2000.0))), events, ..Default::default() };
            let mut ctx = Ctx::new(&self.state, &self.local, &self.theme, 1.0, &self.client, &mut self.registry, &mut self.actions);
            let mut out = self.egui.run_ui(raw, |ui| draw(ui, &mut ctx));
            out.textures_delta.clear();
            self.texts.clear();
            for s in &out.shapes {
                collect(&s.shape, s.clip_rect, &mut self.texts);
            }
        }

        pub fn shows(&self, text: &str) -> bool {
            self.texts.iter().any(|(s, _, _)| s.contains(text))
        }

        /// The text is drawn, and none of it is cut off at the sides.
        pub fn shows_all_of(&self, text: &str) -> bool {
            self.texts.iter().any(|(s, _, cut)| s.contains(text) && !cut)
        }

        /// Click the last thing drawn with this text, then draw once more.
        pub fn click(&mut self, text: &str, mut draw: impl FnMut(&mut egui::Ui, &mut Ctx)) {
            let at = self.texts.iter().rev().find(|(s, _, _)| s.contains(text)).unwrap_or_else(|| panic!("no {text:?} in {:?}", self.texts)).1.center();
            let button = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            self.input(vec![egui::Event::PointerMoved(at)], &mut draw);
            self.input(vec![button(true)], &mut draw);
            self.input(vec![button(false)], &mut draw);
            self.frame(&mut draw);
        }

        pub fn key(&mut self, key: egui::Key, draw: impl FnMut(&mut egui::Ui, &mut Ctx)) {
            self.input(vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }], draw);
        }

        /// What was sent since the last call.
        pub fn sent(&mut self) -> Vec<Command> {
            std::iter::from_fn(|| self.commands.try_recv().ok()).collect()
        }
    }

    fn collect(shape: &egui::Shape, clip: egui::Rect, out: &mut Vec<(String, egui::Rect, bool)>) {
        match shape {
            egui::Shape::Text(t) => {
                let rect = t.visual_bounding_rect();
                let cut = !clip.x_range().expand(1.0).contains(rect.left()) || !clip.x_range().expand(1.0).contains(rect.right());
                out.push((t.galley.text().to_string(), rect, cut));
            }
            egui::Shape::Vec(v) => v.iter().for_each(|s| collect(s, clip, out)),
            _ => {}
        }
    }
}
