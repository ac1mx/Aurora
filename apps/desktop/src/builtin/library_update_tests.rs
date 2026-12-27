//! Automatic updates end to end on the app's side: what the library asks the
//! engine for as events arrive, and the policy the settings turn into.

use super::*;
use crate::builtin::downloads::Downloads;
use client::{Event, Link};
use model::{DownloadPhase, DownloadStatus, InstallState};

struct World {
    registry: extensions::Registry,
    state: client::State,
    local: local::LocalState,
    client: client::Client,
    commands: tokio::sync::mpsc::UnboundedReceiver<Command>,
    flags: crate::builtin::settings::SharedFlags,
    toasts: Vec<String>,
    root: PathBuf,
}

impl World {
    /// Signed in and online, with these games installed at build 5.
    fn new(name: &str, ids: &[AppId]) -> Self {
        let root = std::env::temp_dir().join(format!("aurora-updates-{name}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("steamapps")).unwrap();
        let flags = crate::builtin::settings::SharedFlags::default();
        flags.lock().unwrap().auto_updates = true;
        flags.lock().unwrap().drm_host_ack = true;
        let mut registry = extensions::Registry::default();
        registry.register(Library { flags: Some(flags.clone()), ..Default::default() });
        registry.register(Downloads::new(flags.clone()));
        let (tx, commands) = tokio::sync::mpsc::unbounded_channel();
        let mut w = Self {
            registry, state: Default::default(), local: Default::default(), client: client::Client::from_sender(tx),
            commands, flags, toasts: Vec::new(), root,
        };
        for id in ids {
            w.install(*id, 5);
        }
        w.send(Event::LoggedIn { steam_id: 1, account: "tester".into() });
        w.send(Event::Link(Link::Online));
        w
    }

    /// Write the game's manifest at this build and list it as installed.
    fn install(&mut self, id: AppId, build: u64) {
        let text = format!("\"AppState\" {{ \"appid\" \"{id}\" \"buildid\" \"{build}\" \"InstalledDepots\" {{ \"{}\" {{ \"manifest\" \"{build}\" }} }} }}", id + 1);
        std::fs::write(self.root.join("steamapps").join(format!("appmanifest_{id}.acf")), text).unwrap();
        self.local.games.retain(|g| g.app_id != id);
        self.local.games.push(InstalledGame {
            app_id: id, name: format!("Game {id}"), install_dir: self.root.join(format!("steamapps/common/{id}")), library: self.root.clone(),
            size_on_disk: 0, last_updated: None, last_update_bytes: None, last_played: None, playtime_minutes: None, state: InstallState::Installed,
        });
        self.local.games.sort_by_key(|g| g.app_id);
    }

    fn call<R>(&mut self, f: impl FnOnce(&mut Library, &mut Ctx) -> R) -> R {
        let mut actions = Vec::new();
        let theme = Theme::default();
        let env = extensions::Env { state: &self.state, local: &self.local, theme: &theme, zoom: 1.0, client: &self.client, actions: &mut actions };
        let r = self.registry.with_ext("library", env, f).unwrap();
        self.toasts.extend(actions.into_iter().filter_map(|a| if let extensions::Action::Toast(t) = a { Some(t) } else { None }));
        r
    }

    fn send(&mut self, event: Event) {
        self.state.apply(&event);
        let mut actions = Vec::new();
        let theme = Theme::default();
        let env = extensions::Env { state: &self.state, local: &self.local, theme: &theme, zoom: 1.0, client: &self.client, actions: &mut actions };
        self.registry.broadcast(&event, env);
        self.toasts.extend(actions.into_iter().filter_map(|a| if let extensions::Action::Toast(t) = a { Some(t) } else { None }));
    }

    fn tick(&mut self) {
        let mut actions = Vec::new();
        let theme = Theme::default();
        let env = extensions::Env { state: &self.state, local: &self.local, theme: &theme, zoom: 1.0, client: &self.client, actions: &mut actions };
        self.registry.tick(env);
    }

    fn settings(&mut self, id: AppId, change: impl FnOnce(&mut GameSettings)) {
        self.call(|lib, _| change(lib.games.entry(id).or_default()));
    }

    /// Steam's answer to an update check: every game's newest build.
    fn check(&mut self, builds: &[(AppId, u64)]) {
        self.send(Event::Apps(
            builds
                .iter()
                .map(|(id, build)| model::OwnedApp {
                    app_id: *id,
                    name: format!("Game {id}"),
                    branches: vec![model::Branch { name: "public".into(), build_id: *build, ..Default::default() }],
                    depots: vec![model::DepotInfo { id: id + 1, manifests: vec![("public".into(), *build, 1)], ..Default::default() }],
                    ..Default::default()
                })
                .collect(),
        ));
        self.send(Event::AppsResolved { recheck: Default::default() });
    }

    fn downloading(&mut self, id: AppId, phase: DownloadPhase) {
        self.send(Event::Download(DownloadStatus { app_id: id, phase, ..Default::default() }));
    }

    fn sent(&mut self) -> Vec<Command> {
        std::iter::from_fn(|| self.commands.try_recv().ok()).collect()
    }

    /// Updates queued by themselves since last asked.
    fn auto(&mut self) -> Vec<AppId> {
        self.sent().into_iter().filter_map(|c| if let Command::AutoInstall(r) = c { Some(r.app_id) } else { None }).collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn launched(commands: &[Command]) -> Vec<AppId> {
    commands.iter().filter_map(|c| if let Command::Launch { app_id, .. } = c { Some(*app_id) } else { None }).collect()
}

#[test]
fn a_new_build_found_by_the_check_is_queued() {
    let mut w = World::new("check", &[10, 20]);
    w.send(Event::UpdateWindow { open: true });
    // The library saved at the last sign-in isn't Steam's answer yet.
    assert!(w.auto().is_empty());
    w.check(&[(10, 5), (20, 5)]);
    assert!(w.auto().is_empty());
    w.check(&[(10, 5), (20, 6)]);
    assert_eq!(w.auto(), [20]);
}

#[test]
fn a_game_its_manifest_flags_is_queued_too() {
    let mut w = World::new("flag", &[10]);
    w.local.games[0].state = InstallState::UpdateRequired;
    w.send(Event::UpdateWindow { open: true });
    w.check(&[(10, 5)]);
    assert_eq!(w.auto(), [10]);
}

#[test]
fn the_switch_the_game_and_what_runs_are_respected() {
    let mut w = World::new("respect", &[10, 20, 30, 40, 50]);
    w.send(Event::UpdateWindow { open: true });
    w.settings(10, |s| s.auto_update = 1);
    w.send(Event::GameStarted { app_id: 20 });
    w.downloading(30, DownloadPhase::Downloading);
    w.send(Event::DownloadQueue(vec![40]));
    let newer: Vec<(AppId, u64)> = [10, 20, 30, 40, 50].map(|id| (id, 6)).into();
    w.flags.lock().unwrap().auto_updates = false;
    w.check(&newer);
    assert!(w.auto().is_empty());
    w.flags.lock().unwrap().auto_updates = true;
    w.check(&newer);
    assert_eq!(w.auto(), [50]);
    // Its turn when the game closes.
    w.send(Event::GameStopped { app_id: 20 });
    assert_eq!(w.auto(), [20]);
}

#[test]
fn a_cancelled_or_failed_update_isnt_queued_again_until_something_changes() {
    let mut w = World::new("loop", &[10, 20]);
    w.send(Event::UpdateWindow { open: true });
    w.check(&[(10, 6), (20, 6)]);
    assert_eq!(w.auto(), [10, 20]);
    w.downloading(10, DownloadPhase::Downloading);
    w.send(Event::DownloadFinished { app_id: 10, result: Err("cancelled".into()) });
    w.send(Event::DownloadQueue(vec![])); // 20 removed from the queue
    for _ in 0..3 {
        w.check(&[(10, 6), (20, 6)]);
        w.send(Event::GameStopped { app_id: 99 });
    }
    assert!(w.auto().is_empty());
    w.check(&[(10, 7), (20, 6)]);
    assert_eq!(w.auto(), [10], "a newer build");
    // The schedule's next window tries again.
    w.downloading(10, DownloadPhase::Failed);
    w.send(Event::UpdateWindow { open: false });
    w.check(&[(10, 7), (20, 6)]);
    assert!(w.auto().is_empty());
    w.call(|lib, _| lib.builds.clear());
    w.send(Event::UpdateWindow { open: true });
    assert_eq!(w.auto(), [10, 20]);
}

#[test]
fn an_update_started_by_hand_and_removed_doesnt_come_back() {
    let mut w = World::new("hand", &[10]);
    w.check(&[(10, 6)]);
    let root = w.root.clone();
    // Not held back by the schedule.
    w.send(Event::UpdateWindow { open: false });
    w.call(|lib, cx| lib.queue_update_game(cx, 10, root));
    assert!(w.sent().iter().any(|c| matches!(c, Command::Install(r) if r.app_id == 10)));
    w.send(Event::GameStopped { app_id: 99 });
    assert!(w.auto().is_empty());
}

#[test]
fn high_priority_is_queued_first() {
    let mut w = World::new("priority", &[10, 20, 30]);
    w.settings(30, |s| s.auto_update = 2);
    w.send(Event::UpdateWindow { open: true });
    w.check(&[(10, 6), (20, 6), (30, 6)]);
    assert_eq!(w.auto(), [30, 10, 20]);
}

#[test]
fn the_window_opening_queues_what_waited() {
    let mut w = World::new("window", &[10]);
    w.send(Event::UpdateWindow { open: false });
    w.check(&[(10, 6)]);
    assert!(w.auto().is_empty());
    w.send(Event::UpdateWindow { open: true });
    assert_eq!(w.auto(), [10]);
}

#[test]
fn every_setting_reaches_the_engine_when_it_changes() {
    let mut w = World::new("policy", &[]);
    let policies = |w: &mut World| w.sent().into_iter().filter_map(|c| if let Command::DownloadPolicy(p) = c { Some(p) } else { None }).collect::<Vec<_>>();
    let first = policies(&mut w);
    assert_eq!(first, [client::update_policy::DownloadPolicy { auto_updates: true, ..Default::default() }], "at sign-in");
    w.tick();
    assert!(policies(&mut w).is_empty());
    // Properties, or Big Picture's Manage page.
    w.settings(10, |s| (s.auto_update, s.background) = (1, 2));
    w.call(|lib, _| {
        lib.set_game_auto_update(20, 2);
        lib.set_game_background_downloads(20, 1);
    });
    let theme = Theme::default();
    let mut actions = Vec::new();
    let env = extensions::Env { state: &w.state, local: &w.local, theme: &theme, zoom: 1.0, client: &w.client, actions: &mut actions };
    w.registry.with_ext::<Downloads, _>("downloads", env, |d, cx| {
        let mut s = d.tv_settings();
        (s.schedule, s.schedule_from, s.schedule_to, s.while_playing) = (true, 22, 6, true);
        d.tv_apply(cx, s);
    });
    w.flags.lock().unwrap().auto_updates = false;
    w.tick();
    assert_eq!(policies(&mut w), [client::update_policy::DownloadPolicy {
        auto_updates: false, window: Some((22, 6)), while_playing: true,
        allow: [20].into(), never: [10].into(), on_launch: [10].into(), high_priority: [20].into(),
    }]);
    w.send(Event::LoggedIn { steam_id: 1, account: "tester".into() });
    assert_eq!(policies(&mut w).len(), 1, "again after signing in again");
}

#[test]
fn downloads_say_what_an_update_waits_for() {
    let mut w = World::new("notes", &[10, 20]);
    w.settings(10, |s| s.auto_update = 1);
    let note = |w: &mut World, schedule: bool, id: AppId| {
        let theme = Theme::default();
        let mut actions = Vec::new();
        let env = extensions::Env { state: &w.state, local: &w.local, theme: &theme, zoom: 1.0, client: &w.client, actions: &mut actions };
        w.registry.with_ext::<Downloads, _>("downloads", env, |d, cx| {
            let mut s = d.tv_settings();
            s.schedule = schedule;
            d.tv_apply(cx, s);
            d.tick(cx);
            (d.update_note(cx.state, id), d.waits_for_game(cx.state, id))
        }).unwrap()
    };
    w.send(Event::UpdateWindow { open: false });
    assert_eq!(note(&mut w, true, 10).0.as_deref(), Some("Updates when you launch it"));
    assert_eq!(note(&mut w, true, 20), (Some("Waiting for the update schedule: starts at 01:00".into()), false));
    w.send(Event::UpdateWindow { open: true });
    assert_eq!(note(&mut w, true, 20).0, None);
    w.send(Event::GameStarted { app_id: 10 });
    assert!(note(&mut w, false, 20).1);
    w.settings(20, |s| s.background = 1);
    assert!(!note(&mut w, false, 20).1);
}

#[test]
fn launching_updates_the_game_first_and_then_starts_it() {
    let mut w = World::new("launch", &[10]);
    w.settings(10, |s| s.auto_update = 1);
    w.send(Event::UpdateWindow { open: true });
    w.check(&[(10, 6)]);
    assert!(w.auto().is_empty());
    assert_eq!(w.call(|lib, cx| lib.main_action(cx, 10)), MainAction::Play);
    w.call(|lib, cx| lib.run_main_action(cx, 10));
    let sent = w.sent();
    assert!(sent.iter().any(|c| matches!(c, Command::Install(r) if r.app_id == 10)));
    assert!(sent.iter().any(|c| matches!(c, Command::DownloadFirst { app_id: 10 })));
    assert!(launched(&sent).is_empty());
    w.downloading(10, DownloadPhase::Downloading);
    assert!(launched(&w.sent()).is_empty());
    w.send(Event::DownloadFinished { app_id: 10, result: Ok(String::new()) });
    assert_eq!(launched(&w.sent()), [10]);
    w.send(Event::DownloadFinished { app_id: 10, result: Ok(String::new()) });
    assert!(launched(&w.sent()).is_empty(), "once");
}

#[test]
fn launching_starts_the_game_as_it_is_when_it_cant_be_updated() {
    let mut w = World::new("launch-anyway", &[10, 20]);
    w.check(&[(10, 6), (20, 5)]);
    let play = |w: &mut World, id: AppId| {
        let dir = w.root.clone();
        w.call(|lib, cx| lib.launch_or_notice(cx, id, dir, Default::default()));
        launched(&w.sent())
    };
    assert_eq!(play(&mut w, 20), [20], "up to date");
    assert!(play(&mut w, 10).is_empty());
    w.downloading(10, DownloadPhase::Downloading);
    w.send(Event::DownloadFinished { app_id: 10, result: Err("cancelled".into()) });
    assert!(launched(&w.sent()).is_empty());
    assert_eq!(play(&mut w, 10), [10], "the update was cancelled");
    w.check(&[(10, 7), (20, 5)]);
    assert!(play(&mut w, 10).is_empty(), "a newer one");
    w.call(|lib, _| lib.launch_after_update.clear());
    w.send(Event::DownloadQueue(vec![]));
    w.state.downloads.clear();
    w.send(Event::Link(Link::Offline));
    assert_eq!(play(&mut w, 10), [10], "offline");
}

/// Game 20 downloads; 10 has an update and is played.
fn queued_launch(name: &str) -> World {
    let mut w = World::new(name, &[10, 20]);
    w.check(&[(10, 6), (20, 5)]);
    w.downloading(20, DownloadPhase::Downloading);
    let dir = w.root.clone();
    w.call(|lib, cx| lib.launch_or_notice(cx, 10, dir, Default::default()));
    let sent = w.sent();
    assert!(launched(&sent).is_empty());
    assert!(sent.iter().any(|c| matches!(c, Command::DownloadFirst { app_id: 10 })));
    w.send(Event::DownloadQueue(vec![10]));
    w
}

#[test]
fn a_launch_whose_update_waited_in_the_queue_still_happens() {
    let mut w = queued_launch("waited");
    // As the engine reports it: out of the queue, then running a moment later.
    w.send(Event::DownloadQueue(vec![20]));
    w.send(Event::GameStopped { app_id: 99 });
    w.downloading(10, DownloadPhase::Downloading);
    w.send(Event::DownloadFinished { app_id: 10, result: Ok(String::new()) });
    assert_eq!(launched(&w.sent()), [10]);
}

#[test]
fn a_queued_update_the_player_removes_doesnt_hold_the_game_back() {
    let mut w = queued_launch("removed");
    w.send(Event::DownloadQueue(vec![]));
    w.send(Event::DownloadRemoved { app_id: 10 });
    // Not queued again by itself either.
    w.send(Event::UpdateWindow { open: true });
    assert!(w.auto().is_empty());
    let dir = w.root.clone();
    w.call(|lib, cx| lib.launch_or_notice(cx, 10, dir, Default::default()));
    assert_eq!(launched(&w.sent()), [10], "it starts as it is");
    // Updated by hand later, it doesn't start by itself.
    w.send(Event::DownloadFinished { app_id: 10, result: Ok(String::new()) });
    assert!(launched(&w.sent()).is_empty());
}

#[test]
fn an_update_refused_while_its_game_runs_is_tried_again() {
    let mut w = World::new("refused", &[10, 20]);
    w.send(Event::UpdateWindow { open: true });
    // Two games at once: only the last one started is known here.
    w.send(Event::GameStarted { app_id: 10 });
    w.send(Event::GameStarted { app_id: 20 });
    w.check(&[(10, 6), (20, 5)]);
    assert_eq!(w.auto(), [10]);
    w.send(Event::AutoInstallRefused { app_id: 10 });
    assert!(w.auto().is_empty(), "not in a loop");
    w.send(Event::GameStopped { app_id: 10 });
    assert_eq!(w.auto(), [10]);
}

#[test]
fn the_pause_notice_follows_each_games_choice() {
    let mut w = World::new("pause", &[]);
    w.settings(10, |s| s.background = 1);
    w.tick();
    w.downloading(10, DownloadPhase::Downloading);
    w.send(Event::GameStarted { app_id: 20 });
    assert!(w.toasts.is_empty());
    w.send(Event::GameStopped { app_id: 20 });
    w.settings(10, |s| s.background = 0);
    w.tick();
    w.send(Event::GameStarted { app_id: 20 });
    assert_eq!(w.toasts, ["Downloads paused while you play"]);
    // The engine does the pausing; nothing left to resume from here.
    assert!(!w.sent().iter().any(|c| matches!(c, Command::PauseDownload { .. } | Command::ResumeDownload { .. })));
}

#[test]
fn applying_a_choice_to_a_running_download_doesnt_cancel_it_first() {
    let mut w = World::new("apply", &[10]);
    w.check(&[(10, 6)]);
    w.downloading(10, DownloadPhase::Downloading);
    w.sent();
    w.settings(10, |s| drop(s.disabled_dlc.insert(11)));
    let root = w.root.clone();
    w.call(|lib, cx| lib.apply_game_changes(cx, 10, root));
    // The engine restarts it by itself; a cancel would forget a repair.
    assert!(matches!(&w.sent()[..], [Command::Install(r)] if r.skip_dlc == [11]));
}

#[test]
fn a_game_the_account_doesnt_have_just_starts() {
    let mut w = World::new("not-owned", &[10, 20]);
    w.local.games[0].state = InstallState::UpdateRequired;
    w.send(Event::UpdateWindow { open: true });
    w.check(&[(20, 5)]);
    assert!(w.auto().is_empty());
    assert_eq!(w.call(|lib, cx| lib.main_action(cx, 10)), MainAction::Play);
    assert!(w.call(|lib, cx| lib.games_needing_update(cx)).is_empty());
    w.call(|lib, cx| lib.run_main_action(cx, 10));
    let sent = w.sent();
    assert_eq!(launched(&sent), [10], "the first time");
    assert!(!sent.iter().any(|c| matches!(c, Command::Install(_))));
    // In the library after all: the update is offered.
    w.check(&[(10, 5), (20, 5)]);
    assert_eq!(w.auto(), [10]);
}

impl World {
    /// The player confirms the uninstall. Was anything started?
    fn uninstall(&mut self, id: AppId) -> bool {
        let g = self.local.games.iter().find(|g| g.app_id == id).unwrap().clone();
        std::fs::create_dir_all(&g.install_dir).unwrap();
        std::fs::write(g.install_dir.join("game.bin"), "x").unwrap();
        let name = g.name.clone();
        self.call(|lib, cx| lib.start_uninstall_bg(cx, egui::Context::default(), g, name))
    }

    /// Deleted, once a deletion had the time to run.
    fn deleted(&mut self, id: AppId) -> bool {
        let gone = |w: &Self| !w.root.join(format!("steamapps/appmanifest_{id}.acf")).exists();
        for _ in 0..200 {
            if !self.call(|lib, _| lib.uninstalling.get(&id).is_some_and(|j| j.waiting.is_none() && j.result.lock().unwrap().is_none())) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(gone(self), !self.root.join(format!("steamapps/common/{id}")).exists());
        gone(self)
    }
}

fn cancels(commands: &[Command]) -> usize {
    commands.iter().filter(|c| matches!(c, Command::CancelDownload { .. })).count()
}

#[test]
fn uninstalling_waits_until_the_engine_let_go_of_the_download() {
    let mut w = World::new("uninstall", &[10, 20, 30]);
    w.check(&[(10, 6), (20, 6), (30, 5)]);
    w.send(Event::DownloadQueue(vec![10, 20]));
    w.sent();
    // Queued.
    assert!(w.uninstall(10));
    assert_eq!(cancels(&w.sent()), 1);
    assert_eq!(w.toasts, ["Stopping the download…"]);
    assert_eq!(w.call(|lib, cx| lib.main_action(cx, 10)), MainAction::Uninstalling);
    assert!(!w.uninstall(10), "once");
    // The queue without it isn't the answer: it may be running now.
    w.send(Event::DownloadQueue(vec![20]));
    assert!(!w.deleted(10));
    w.send(Event::DownloadRemoved { app_id: 10 });
    assert!(w.deleted(10));
    // Running, with the player waiting to play it.
    w.send(Event::DownloadQueue(vec![]));
    w.downloading(20, DownloadPhase::Downloading);
    w.call(|lib, cx| lib.launch_or_notice(cx, 20, PathBuf::new(), Default::default()));
    w.toasts.clear();
    assert!(w.uninstall(20));
    assert!(!w.deleted(20));
    // It was done at that very moment.
    w.send(Event::DownloadFinished { app_id: 20, result: Ok(String::new()) });
    assert!(w.deleted(20));
    assert!(launched(&w.sent()).is_empty());
    assert_eq!(w.toasts, ["Stopping the download…"], "not \"ready to play\"");
    // The engine answers the cancel too.
    w.send(Event::DownloadRemoved { app_id: 20 });
    // No download that the app knows of: the engine has the last word.
    w.toasts.clear();
    assert!(w.uninstall(30));
    assert_eq!(w.toasts, ["Uninstalling…"]);
    assert_eq!(cancels(&w.sent()), 1, "one from the last run mustn't come back");
    assert!(!w.deleted(30));
    w.send(Event::DownloadRemoved { app_id: 30 });
    assert!(w.deleted(30));
}

#[test]
fn uninstalling_waits_for_a_download_that_only_just_began() {
    let mut w = World::new("uninstall-began", &[10]);
    w.check(&[(10, 6)]);
    w.send(Event::DownloadQueue(vec![10]));
    // Out of the queue and running, but its first progress isn't here yet.
    w.send(Event::DownloadQueue(vec![]));
    w.toasts.clear();
    assert!(w.uninstall(10));
    assert_eq!(cancels(&w.sent()), 1);
    assert!(!w.deleted(10));
    w.send(Event::DownloadFinished { app_id: 10, result: Err("cancelled".into()) });
    assert!(w.deleted(10));
    assert_eq!(w.toasts, ["Uninstalling…"], "not \"Download failed\"");
}

#[test]
fn uninstalling_while_signed_out_doesnt_wait_for_an_answer() {
    let mut w = World::new("uninstall-signed-out", &[10]);
    w.send(Event::LoggedOut { reason: String::new() });
    assert!(w.uninstall(10));
    assert!(w.deleted(10));
}

#[test]
fn a_waiting_uninstall_ends_with_the_session_or_the_players_mind() {
    let mut w = World::new("uninstall-off", &[10]);
    w.check(&[(10, 6)]);
    let start = |w: &mut World| {
        w.downloading(10, DownloadPhase::Downloading);
        assert!(w.uninstall(10));
        w.sent();
        w.toasts.clear();
    };
    // Play doesn't start what is about to be deleted.
    start(&mut w);
    w.call(|lib, cx| lib.launch_or_notice(cx, 10, PathBuf::new(), Default::default()));
    assert!(w.sent().is_empty());
    assert_eq!(w.toasts, ["Game 10 is being uninstalled."]);
    // Offline for a moment: the engine still answers.
    w.send(Event::Link(Link::Offline));
    assert!(w.call(|lib, _| lib.uninstall_waits(10)));
    w.send(Event::Link(Link::Online));
    // Kept.
    w.call(|lib, cx| lib.cancel_uninstall(cx, 10));
    w.send(Event::DownloadFinished { app_id: 10, result: Err("cancelled".into()) });
    assert!(!w.deleted(10));
    // Updated after all.
    start(&mut w);
    let root = w.root.clone();
    w.call(|lib, cx| lib.queue_update_game(cx, 10, root));
    assert!(matches!(&w.sent()[..], [Command::Install(_)]));
    w.send(Event::DownloadFinished { app_id: 10, result: Ok(String::new()) });
    assert!(!w.deleted(10));
    // Signed out.
    start(&mut w);
    w.send(Event::LoggedOut { reason: String::new() });
    assert_eq!(w.toasts, ["Game 10 stays installed. Only its download was cancelled."]);
    w.send(Event::LoggedIn { steam_id: 2, account: "other".into() });
    w.send(Event::DownloadRemoved { app_id: 10 });
    assert!(!w.deleted(10));
}

#[test]
fn a_game_whose_files_are_in_use_isnt_uninstalled() {
    let mut w = World::new("uninstall-busy", &[10]);
    let blocked = |w: &mut World| {
        let why = w.call(|lib, cx| lib.uninstall_blocked(cx, 10));
        assert_eq!(!w.uninstall(10), why.is_some());
        why.is_some()
    };
    w.send(Event::MoveProgress { app_id: 10, done_bytes: 1, total_bytes: 2 });
    assert!(blocked(&mut w));
    w.state.moving.clear();
    w.send(Event::BackupProgress { app_id: 10, done_bytes: 1, total_bytes: 2 });
    assert!(blocked(&mut w));
    w.state.backing_up.clear();
    w.downloading(10, DownloadPhase::Verifying);
    assert!(blocked(&mut w));
    w.state.downloads.clear();
    w.send(Event::CloudSyncing { app_id: 10 });
    assert!(blocked(&mut w));
    w.state.cloud_syncing.clear();
    w.send(Event::GameStarted { app_id: 10 });
    assert!(blocked(&mut w));
    assert!(w.sent().iter().all(|c| !matches!(c, Command::CancelDownload { .. })));
    w.send(Event::GameStopped { app_id: 10 });
    // Began while the download was being stopped.
    w.downloading(10, DownloadPhase::Downloading);
    assert!(w.uninstall(10));
    w.send(Event::GameStarted { app_id: 10 });
    w.send(Event::DownloadFinished { app_id: 10, result: Err("cancelled".into()) });
    assert!(!w.deleted(10));
    assert!(!w.call(|lib, _| lib.uninstalling.contains_key(&10)));
}
