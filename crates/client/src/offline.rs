//! What offline mode needs, kept on disk per account (under
//! `<config>/offline/<account id>/`), like Steam's own client does:
//!
//! - `account.json`: the last successful sign-in (name, avatar, country,
//!   owned apps from PICS with launch options and cloud settings, friends).
//! - `playtime.json`: play sessions while not connected to Steam.
//! - `cloud-pending.json`: games whose saves still need uploading.
//! - `stats/<app>.json`: a game's stats and achievements, with changes made
//!   offline that still need sending.
//!
//! Nothing here is a credential; refresh tokens live in the OS credential
//! store (or `0600` fallback file).

use crate::ipc::protocol::Stats;
use model::{AppId, OwnedApp, Persona, Relationship, SteamId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Send play time and stats recorded offline to Steam once back online
/// (`Player.RecordDisconnectedPlaytime`, `ClientStoreUserStats2`), as
/// Steam's own client does.
pub const SEND_TO_STEAM: bool = true;

pub(crate) fn dir(steam_id: SteamId) -> PathBuf {
    crate::store::config_dir().join("offline").join(model::account_id(steam_id).to_string())
}

pub(crate) fn read<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Write through a private (0600) unique temporary file so a crash never leaves half a file.
pub(crate) fn write<T: Serialize>(path: &Path, value: &T) {
    let Ok(json) = serde_json::to_string(value) else { return };
    if let Err(e) = crate::store::write_private(path, json.as_bytes()) {
        tracing::warn!("couldn't save {}: {e}", path.display());
    }
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Bump when ownership rules change. Older snapshots can still provide
/// identity and friends but cannot attest ownership again until sign-in.
pub(crate) const OWNERSHIP_VERSION: u32 = 2;

/// The last successful sign-in, enough to show the library offline.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountCache {
    pub steam_id: SteamId,
    pub account: String,
    pub persona_name: String,
    pub avatar_hash: Option<String>,
    pub country: String,
    pub apps: Vec<OwnedApp>,
    pub(crate) ownership_version: u32,
    pub friends: Vec<(SteamId, Relationship)>,
    /// Friends' names and avatars (their status isn't kept: it's unknown offline).
    pub personas: Vec<Persona>,
    /// Unix seconds of the snapshot.
    pub saved: u64,
}

pub fn load_account(steam_id: SteamId) -> Option<AccountCache> {
    read(&dir(steam_id).join("account.json")).and_then(|cache| checked_account(cache, steam_id))
}

fn checked_account(mut cache: AccountCache, steam_id: SteamId) -> Option<AccountCache> {
    if cache.steam_id != steam_id || steam_id == 0 {
        return None;
    }
    if cache.ownership_version != OWNERSHIP_VERSION {
        cache.apps.clear();
    }
    Some(cache)
}

/// Persist as background work, but never let an older queued snapshot win
/// just because it reached the blocking pool after a newer one.
pub(crate) fn queue_account_save(cache: AccountCache) {
    if cache.steam_id == 0 || cache.ownership_version != OWNERSHIP_VERSION {
        return;
    }
    static NEXT: AtomicU64 = AtomicU64::new(1);
    static SAVES: Mutex<BTreeMap<SteamId, u64>> = Mutex::new(BTreeMap::new());
    let revision = NEXT.fetch_add(1, Ordering::Relaxed);
    tokio::task::spawn_blocking(move || {
        save_account_in_order(&SAVES, cache.steam_id, revision, || {
            write(&dir(cache.steam_id).join("account.json"), &cache);
        });
    });
}

fn save_account_in_order(
    saves: &Mutex<BTreeMap<SteamId, u64>>,
    steam_id: SteamId,
    revision: u64,
    save: impl FnOnce(),
) {
    let mut saves = saves.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let latest = saves.entry(steam_id).or_default();
    if revision > *latest {
        save();
        *latest = revision;
    }
}

/// One stretch of play while not connected to Steam.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaySession {
    pub app_id: AppId,
    /// Unix seconds.
    pub start: u64,
    pub seconds: u64,
    /// Played in offline mode (`false`: the connection dropped while playing).
    pub offline: bool,
    /// Sent to Steam since.
    #[serde(default)]
    pub reported: bool,
}

fn playtime_path(steam_id: SteamId) -> PathBuf {
    dir(steam_id).join("playtime.json")
}

pub fn play_sessions(steam_id: SteamId) -> Vec<PlaySession> {
    play_sessions_at(&playtime_path(steam_id))
}

fn play_sessions_at(path: &Path) -> Vec<PlaySession> {
    read(path).unwrap_or_default()
}

pub fn record_play(steam_id: SteamId, s: PlaySession) {
    record_play_at(&playtime_path(steam_id), s);
}

fn record_play_at(path: &Path, s: PlaySession) {
    if s.seconds == 0 {
        return;
    }
    let mut list = play_sessions_at(path);
    list.push(s);
    write(path, &list);
}

/// Mark these sessions as sent to Steam.
pub fn mark_reported(steam_id: SteamId, sent: &[PlaySession]) {
    mark_reported_at(&playtime_path(steam_id), sent);
}

fn mark_reported_at(path: &Path, sent: &[PlaySession]) {
    let mut list = play_sessions_at(path);
    for s in list.iter_mut() {
        if sent.iter().any(|x| x.app_id == s.app_id && x.start == s.start && x.seconds == s.seconds && x.offline == s.offline) {
            s.reported = true;
        }
    }
    write(path, &list);
}

/// Per game: (seconds played while not connected, of those not on Steam yet).
pub fn playtime_totals(sessions: &[PlaySession]) -> Vec<(AppId, u64, u64)> {
    let mut by_app: BTreeMap<AppId, (u64, u64)> = BTreeMap::new();
    for s in sessions {
        let e = by_app.entry(s.app_id).or_default();
        e.0 += s.seconds;
        if !s.reported {
            e.1 += s.seconds;
        }
    }
    by_app.into_iter().map(|(a, (total, pending))| (a, total, pending)).collect()
}

/// Games whose saves changed while offline: (app, install folder).
fn cloud_path(steam_id: SteamId) -> PathBuf {
    dir(steam_id).join("cloud-pending.json")
}

pub fn cloud_pending(steam_id: SteamId) -> Vec<(AppId, PathBuf)> {
    read(&cloud_path(steam_id)).unwrap_or_default()
}

pub fn add_cloud_pending(steam_id: SteamId, app_id: AppId, install_dir: &Path) {
    let mut list = cloud_pending(steam_id);
    list.retain(|(a, _)| *a != app_id);
    list.push((app_id, install_dir.to_path_buf()));
    write(&cloud_path(steam_id), &list);
}

pub fn remove_cloud_pending(steam_id: SteamId, app_id: AppId) {
    let mut list = cloud_pending(steam_id);
    let before = list.len();
    list.retain(|(a, _)| *a != app_id);
    if list.len() != before {
        write(&cloud_path(steam_id), &list);
    }
}

/// A game's stats as last loaded from Steam, plus changes made offline.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GameStats {
    pub stats: Option<Stats>,
    /// Stat id -> value, stored by the game while offline.
    pub pending: BTreeMap<u32, u32>,
    /// The game asked for a reset while offline.
    pub reset: bool,
}

impl GameStats {
    /// There's something Steam doesn't have yet.
    pub fn is_waiting(&self) -> bool {
        self.reset || !self.pending.is_empty()
    }

    /// Forget what Steam now has, but not what the game stored since.
    fn forget(&mut self, sent: &GameStats) {
        // A reset since then dropped what was sent.
        if (self.reset && !sent.reset) || sent.pending.keys().any(|id| !self.pending.contains_key(id)) {
            return;
        }
        self.pending.retain(|id, v| sent.pending.get(id) != Some(v));
        self.reset = false;
    }
}

fn stats_path(steam_id: SteamId, app_id: AppId) -> PathBuf {
    dir(steam_id).join("stats").join(format!("{app_id}.json"))
}

pub fn load_stats(steam_id: SteamId, app_id: AppId) -> GameStats {
    read(&stats_path(steam_id, app_id)).unwrap_or_default()
}

pub fn save_stats(steam_id: SteamId, app_id: AppId, s: &GameStats) {
    write(&stats_path(steam_id, app_id), s);
}

/// Remember stats Steam just sent (keeps pending offline changes).
pub fn remember_stats(steam_id: SteamId, app_id: AppId, stats: &Stats) {
    let mut g = load_stats(steam_id, app_id);
    g.stats = Some(stats.clone());
    save_stats(steam_id, app_id, &g);
}

/// The game stored stats while offline: keep them for later and show them
/// to the game next time it starts offline.
pub fn store_offline(steam_id: SteamId, app_id: AppId, values: &[(u32, u32)], reset: bool) {
    let mut g = load_stats(steam_id, app_id);
    if reset {
        g.reset = true;
        g.pending.clear();
    }
    for &(id, v) in values {
        g.pending.insert(id, v);
    }
    save_stats(steam_id, app_id, &g);
}

/// Cached stats with offline changes applied, for a game starting offline.
pub fn offline_view(g: &GameStats) -> Option<Stats> {
    let mut s = g.stats.clone()?;
    if g.reset {
        for st in &mut s.stats {
            st.value = st.default;
        }
        for a in &mut s.achievements {
            a.unlocked = false;
            a.unlock_time = 0;
        }
    }
    for st in &mut s.stats {
        if let Some(v) = g.pending.get(&st.id) {
            st.value = *v;
        }
    }
    for a in &mut s.achievements {
        if let Some(bits) = g.pending.get(&a.block) {
            let on = (bits >> a.bit) & 1 == 1;
            if on && !a.unlocked {
                a.unlock_time = now() as u32;
            }
            a.unlocked = on;
        }
    }
    Some(s)
}

/// Every game with stats waiting to be sent.
pub fn stats_pending(steam_id: SteamId) -> Vec<AppId> {
    let Ok(entries) = std::fs::read_dir(dir(steam_id).join("stats")) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| e.path().file_stem()?.to_str()?.parse::<AppId>().ok())
        .filter(|app| load_stats(steam_id, *app).is_waiting())
        .collect()
}

/// The pending changes in `sent` are on Steam now.
pub fn stats_sent(steam_id: SteamId, app_id: AppId, sent: &GameStats) {
    let mut g = load_stats(steam_id, app_id);
    g.forget(sent);
    save_stats(steam_id, app_id, &g);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::protocol::{Achievement, Stat};

    #[test]
    fn old_or_wrong_account_snapshots_cannot_attest_ownership() {
        let cache = AccountCache {
            steam_id: 42,
            account: "example".into(),
            apps: vec![OwnedApp { app_id: 1, ..Default::default() }],
            ..Default::default()
        };
        let legacy = checked_account(cache.clone(), 42).unwrap();
        assert_eq!(legacy.account, "example");
        assert!(legacy.apps.is_empty());
        assert!(checked_account(cache.clone(), 43).is_none());
        let current = AccountCache { ownership_version: OWNERSHIP_VERSION, ..cache };
        assert_eq!(checked_account(current, 42).unwrap().apps.len(), 1);
    }

    #[test]
    fn background_account_saves_cannot_resurrect_an_older_library() {
        use std::cell::RefCell;

        let writes = RefCell::new(BTreeMap::new());
        let saves = Mutex::new(BTreeMap::new());
        let save = |account, revision, apps| {
            save_account_in_order(&saves, account, revision, || {
                writes.borrow_mut().insert(account, apps);
            });
        };
        // A verified empty library can arrive at disk before the older one.
        save(41, 2, vec![]);
        save(41, 1, vec![10]);
        save(42, 1, vec![20]);
        assert_eq!(writes.into_inner(), BTreeMap::from([(41, vec![]), (42, vec![20])]));
    }

    #[test]
    fn totals_split_reported() {
        let s = |app, secs, reported| PlaySession { app_id: app, start: 1, seconds: secs, offline: true, reported };
        let t = playtime_totals(&[s(10, 60, true), s(10, 120, false), s(20, 30, false)]);
        assert_eq!(t, vec![(10, 180, 120), (20, 30, 30)]);
    }

    #[test]
    fn record_play_and_mark_reported_roundtrip() {
        let dir = std::env::temp_dir().join(format!("sir-offline-playtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("playtime.json");

        // Zero-second sessions are ignored.
        record_play_at(&p, PlaySession { app_id: 440, start: 1000, seconds: 0, offline: true, reported: false });
        assert!(play_sessions_at(&p).is_empty());

        let s1 = PlaySession { app_id: 440, start: 1000, seconds: 180, offline: true, reported: false };
        let s2 = PlaySession { app_id: 730, start: 2000, seconds: 90, offline: false, reported: false };
        record_play_at(&p, s1.clone());
        record_play_at(&p, s2.clone());
        assert_eq!(play_sessions_at(&p), vec![s1.clone(), s2.clone()]);

        // Mark only s1 reported; s2 stays pending.
        mark_reported_at(&p, &[s1.clone()]);
        let after = play_sessions_at(&p);
        assert!(after[0].reported);
        assert!(!after[1].reported);
        assert_eq!(playtime_totals(&after), vec![(440, 180, 0), (730, 90, 90)]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stats_stored_while_older_ones_were_sent_still_wait() {
        let stats = |reset, pending: &[(u32, u32)]| GameStats { stats: None, pending: pending.iter().copied().collect(), reset };
        for (sent, now, left) in [
            (stats(true, &[(1, 5)]), stats(true, &[(1, 5)]), stats(false, &[])),
            (stats(false, &[(1, 5), (2, 7)]), stats(false, &[(1, 6), (2, 7), (3, 1)]), stats(false, &[(1, 6), (3, 1)])),
            // Reset in the meantime.
            (stats(false, &[(1, 5)]), stats(true, &[(1, 5)]), stats(true, &[(1, 5)])),
            (stats(true, &[(1, 5), (2, 7)]), stats(true, &[(1, 5)]), stats(true, &[(1, 5)])),
        ] {
            let mut g = now;
            g.forget(&sent);
            assert_eq!((g.reset, g.pending), (left.reset, left.pending));
        }
    }

    #[test]
    fn offline_changes_show_on_top_of_cache() {
        let g = GameStats {
            stats: Some(Stats {
                crc: 1,
                stats: vec![Stat { id: 1, name: "Wins".into(), kind: 1, value: 3, ..Default::default() }, Stat { id: 21, kind: 4, ..Default::default() }],
                achievements: vec![Achievement { name: "A".into(), block: 21, bit: 1, ..Default::default() }],
            }),
            pending: [(1, 5), (21, 0b10)].into_iter().collect(),
            reset: false,
        };
        let v = offline_view(&g).unwrap();
        assert_eq!(v.stats[0].value, 5);
        assert!(v.achievements[0].unlocked);
        assert!(offline_view(&GameStats::default()).is_none());
    }
}
