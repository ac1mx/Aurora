//! Depots an account can't download for a game, remembered between runs.
//!
//! An update only knows a depot is off limits by asking Steam for its key, so
//! the update check keeps what the last run learned. That lets it tell
//! "Steam added content this account can't have" from "there is something new
//! to download".

use model::AppId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skips {
    /// Fingerprint of the game's licenses when this was learned.
    /// Other licenses can make a refused depot available, so the notes only
    /// count while this still matches.
    pub licenses: u64,
    /// Depots Steam refused a key for (not covered by the account's licenses).
    pub excluded: BTreeSet<u32>,
    /// Depots Steam lists but has no key for yet, with the manifest it listed.
    /// A new manifest may come with a key, so it is looked at again.
    pub keyless: BTreeMap<u32, u64>,
}

/// Fallback for saved libraries from before per-game package tracking.
pub fn fingerprint(owned: &HashSet<AppId>) -> u64 {
    let mut ids: Vec<AppId> = owned.iter().copied().collect();
    ids.sort_unstable();
    hash_ids(ids)
}

/// Stable FNV-1a over an ordered sequence of IDs.
pub fn hash_ids(ids: impl IntoIterator<Item = u32>) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for id in ids {
        for byte in id.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

fn path(owner: u64) -> PathBuf {
    crate::store::config_dir().join(format!("depot-skips-{owner}.json"))
}

pub fn stale_games(owner: u64, apps: &std::collections::HashMap<AppId, model::OwnedApp>) -> HashSet<AppId> {
    read_all(&path(owner)).into_iter().filter_map(|(id, s)| {
        (apps.get(&id)?.license_fingerprint? != s.licenses).then_some(id)
    }).collect()
}

pub fn previous(owner: u64, app: AppId) -> Option<Skips> {
    read_all(&path(owner)).remove(&app)
}

/// What is known for `app` under the account's current licenses; nothing when
/// the licenses have changed since.
pub fn load(owner: u64, app: AppId, licenses: u64) -> Skips {
    load_from(&path(owner), app, licenses)
}

pub fn save(owner: u64, app: AppId, skips: &Skips) {
    if let Err(e) = save_to(&path(owner), app, skips) {
        tracing::warn!("couldn't save depot notes for {app}: {e}");
    }
}

fn read_all(path: &Path) -> BTreeMap<AppId, Skips> {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn load_from(path: &Path, app: AppId, licenses: u64) -> Skips {
    read_all(path).remove(&app).filter(|s| s.licenses == licenses).unwrap_or(Skips { licenses, ..Default::default() })
}

fn save_to(path: &Path, app: AppId, skips: &Skips) -> std::io::Result<()> {
    let mut all = read_all(path);
    if skips.excluded.is_empty() && skips.keyless.is_empty() {
        if all.remove(&app).is_none() {
            return Ok(());
        }
    } else {
        all.insert(app, skips.clone());
    }
    let text = serde_json::to_string_pretty(&all).map_err(std::io::Error::other)?;
    crate::store::write_private(path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_follows_the_licensed_set_not_its_order() {
        let a: HashSet<AppId> = [3, 1, 2].into_iter().collect();
        let b: HashSet<AppId> = [1, 2, 3].into_iter().collect();
        let c: HashSet<AppId> = [1, 2, 4].into_iter().collect();
        assert_eq!(fingerprint(&a), fingerprint(&b));
        assert_ne!(fingerprint(&a), fingerprint(&c));
    }

    #[test]
    fn notes_survive_a_restart_but_not_a_license_change() {
        let dir = std::env::temp_dir().join(format!("aurora-skips-{}", std::process::id()));
        let file = dir.join("depot-skips-1.json");
        let _ = std::fs::remove_dir_all(&dir);
        let skips = Skips { licenses: 7, excluded: [2767032, 2767033].into(), keyless: [(5554082, 99)].into() };
        save_to(&file, 2767030, &skips).unwrap();
        assert_eq!(load_from(&file, 2767030, 7), skips);
        // Other licenses may unlock a depot: start over.
        assert_eq!(load_from(&file, 2767030, 8), Skips { licenses: 8, ..Default::default() });
        // Another game has nothing noted.
        assert!(load_from(&file, 5, 7).excluded.is_empty());
        // Nothing left to note removes the entry.
        save_to(&file, 2767030, &Skips { licenses: 7, ..Default::default() }).unwrap();
        assert!(load_from(&file, 2767030, 7).excluded.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
