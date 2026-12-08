//! Steam's answers for game pages (store details, news, store info) saved on
//! disk. A game opened before shows at once, even after a restart or offline,
//! instead of waiting for Steam, so the app can keep only a few games in
//! memory. Off until the app calls [`init`] (tests never touch the disk).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

static DIR: OnceLock<PathBuf> = OnceLock::new();
static WRITES_SINCE_TRIM: AtomicUsize = AtomicUsize::new(0);
static TRIM_RUNNING: AtomicBool = AtomicBool::new(false);

/// Folder size limit; trimmed back to 80% of it at start, oldest first.
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const STAGING_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

fn stage(dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new().prefix(".aurora-store-").suffix(".part").tempfile_in(dir)
}

/// Turn the cache on, in `dir`, and trim it in the background.
pub fn init(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let trim_dir = dir.clone();
    std::thread::spawn(move || trim(&trim_dir));
    let _ = DIR.set(dir);
}

/// Total size of the saved answers (Settings → Storage).
pub fn size() -> u64 {
    let Some(dir) = DIR.get() else { return 0 };
    std::fs::read_dir(dir).map(|r| r.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum()).unwrap_or(0)
}

/// Delete every saved answer.
pub fn clear() {
    if let Some(dir) = DIR.get() {
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::create_dir_all(dir);
    }
}

/// FNV-1a: a stable file name for a URL.
fn path(key: &str) -> Option<PathBuf> {
    let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3));
    DIR.get().map(|d| d.join(format!("{hash:016x}.json")))
}

fn age(path: &Path) -> Option<Duration> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok())
}

/// The saved answer for `key`, if it's younger than `max_age`.
pub(crate) fn read(key: &str, max_age: Duration) -> Option<Vec<u8>> {
    let path = path(key)?;
    age(&path).filter(|a| *a <= max_age)?;
    std::fs::read(path).ok()
}

/// The saved answer for `key`, however old (when Steam can't be reached).
pub(crate) fn read_any(key: &str) -> Option<Vec<u8>> {
    std::fs::read(path(key)?).ok()
}

pub(crate) fn write(key: &str, bytes: &[u8]) {
    let Some(path) = path(key) else { return };
    let Some(dir) = path.parent() else { return };
    let _ = std::fs::create_dir_all(dir);
    // Concurrent requests for the same URL must not share a staging file.
    let Ok(mut tmp) = stage(dir) else { return };
    if tmp.write_all(bytes).is_ok()
        && tmp.persist(&path).is_ok()
        && WRITES_SINCE_TRIM.fetch_add(1, Ordering::Relaxed) >= 64
        && !TRIM_RUNNING.swap(true, Ordering::AcqRel)
    {
        let dir = dir.to_path_buf();
        WRITES_SINCE_TRIM.store(0, Ordering::Relaxed);
        std::thread::spawn(move || {
            trim(&dir);
            TRIM_RUNNING.store(false, Ordering::Release);
        });
    }
}

fn trim(dir: &Path) {
    let Ok(read) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = read
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let m = e.metadata().ok()?;
            let modified = m.modified().ok()?;
            // Staged files are not cache entries. Only reap abandoned writes,
            // including old fixed-name .part files from previous versions.
            if path.extension().is_some_and(|ext| ext == "part") {
                if modified.elapsed().is_ok_and(|elapsed| elapsed >= STAGING_MAX_AGE) {
                    let _ = std::fs::remove_file(path);
                }
                return None;
            }
            Some((modified, m.len(), path))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= MAX_BYTES {
        return;
    }
    files.sort_by_key(|f| f.0);
    for (_, len, path) in files {
        if total <= MAX_BYTES * 8 / 10 {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_same_key_staging_publishes_only_complete_answers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("answer.json");
        std::fs::write(&path, b"old").unwrap();
        let mut first = stage(dir.path()).unwrap();
        let mut second = stage(dir.path()).unwrap();
        assert_ne!(first.path(), second.path());
        first.write_all(b"first ").unwrap();
        second.write_all(b"second ").unwrap();
        trim(dir.path());
        assert!(first.path().exists() && second.path().exists());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        first.write_all(b"answer").unwrap();
        second.write_all(b"answer").unwrap();
        first.persist(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first answer");
        second.persist(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second answer");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn trim_reaps_only_old_staging_files() {
        let dir = tempfile::tempdir().unwrap();
        let abandoned = dir.path().join("old.part");
        let fresh = stage(dir.path()).unwrap();
        std::fs::File::create(&abandoned)
            .unwrap()
            .set_modified(SystemTime::now() - STAGING_MAX_AGE - Duration::from_secs(60))
            .unwrap();
        trim(dir.path());
        assert!(!abandoned.exists());
        assert!(fresh.path().exists());
    }
}
