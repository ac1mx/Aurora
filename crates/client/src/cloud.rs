//! Steam Cloud: keeps a game's saves the same on every PC, like Steam does.
//!
//! Two kinds of games:
//! - games that save through Steam's API keep files in
//!   `<Steam>/userdata/<account>/<app>/remote/`;
//! - Auto-Cloud games save into their own folders, which their app info
//!   lists (e.g. `%WinMyDocuments%My Games/Foo/*.sav`).
//!
//! Before a game starts, newer cloud files are downloaded; after it closes,
//! changed files are uploaded. A small record of the last sync tells
//! "changed here", "changed in the cloud" and "changed in both" (a conflict
//! the player decides) apart. Local files are backed up before replacing.

use model::{AppId, CloudConfig, CloudConflict, CloudReport};
use net::Connection;
use proto::*;
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// What to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Look only: report what would change.
    Check,
    /// Before playing: bring down newer cloud files.
    Download,
    /// After playing: send up changed files.
    Upload,
    /// Both directions.
    Sync,
}

/// Everything a sync needs to know about the game on this PC.
#[derive(Debug, Clone)]
pub struct Target {
    pub app_id: AppId,
    pub steam_id: u64,
    pub install_dir: PathBuf,
    pub steam_root: Option<PathBuf>,
    pub config: Option<CloudConfig>,
    pub cell_id: u32,
    /// Linux, a game run with Proton: its Windows user folder inside the
    /// Proton prefix (`…/pfx/drive_c/users/steamuser`), where its Windows
    /// save locations really are. Set before the prefix exists, too: Proton
    /// keeps what is already there when it creates the rest.
    pub prefix_user: Option<PathBuf>,
}

impl Target {
    fn account(&self) -> u32 {
        (self.steam_id & 0xFFFF_FFFF) as u32
    }

    /// Where API-saved files live.
    fn remote_dir(&self) -> PathBuf {
        let root = self.steam_root.clone().unwrap_or_else(|| crate::store::config_dir().join("steam"));
        root.join("userdata").join(self.account().to_string()).join(self.app_id.to_string()).join("remote")
    }

    /// Folder for a Steam root name like "WinMyDocuments" or "%GameInstall%".
    fn root_dir(&self, root: &str) -> Option<PathBuf> {
        let key = root.trim_matches('%').to_lowercase();
        // A Proton game: Windows folders are inside its prefix.
        if let Some(u) = &self.prefix_user {
            let sub = match key.as_str() {
                "winmydocuments" => Some("Documents"),
                "winappdatalocal" => Some("AppData/Local"),
                "winappdataroaming" => Some("AppData/Roaming"),
                "winappdatalocallow" => Some("AppData/LocalLow"),
                "winsavedgames" => Some("Saved Games"),
                "winpictures" => Some("Pictures"),
                "winvideos" => Some("Videos"),
                "winmusic" => Some("Music"),
                _ => None,
            };
            if let Some(sub) = sub {
                return Some(u.join(sub));
            }
        }
        let user = directories::UserDirs::new();
        let base = directories::BaseDirs::new();
        let home = base.as_ref().map(|b| b.home_dir().to_path_buf());
        Some(match key.as_str() {
            "gameinstall" => self.install_dir.clone(),
            "steamclouddocuments" => self.remote_dir(),
            "winmydocuments" if cfg!(target_os = "windows") => user.as_ref()?.document_dir()?.to_path_buf(),
            "winappdatalocal" if cfg!(target_os = "windows") => base.as_ref()?.data_local_dir().to_path_buf(),
            "winappdataroaming" if cfg!(target_os = "windows") => base.as_ref()?.data_dir().to_path_buf(),
            "winappdatalocallow" if cfg!(target_os = "windows") => home?.join("AppData").join("LocalLow"),
            "winsavedgames" if cfg!(target_os = "windows") => home?.join("Saved Games"),
            "winpictures" if cfg!(target_os = "windows") => user.as_ref()?.picture_dir()?.to_path_buf(),
            "winvideos" if cfg!(target_os = "windows") => user.as_ref()?.video_dir()?.to_path_buf(),
            "winmusic" if cfg!(target_os = "windows") => user.as_ref()?.audio_dir()?.to_path_buf(),
            // Steam's Linux roots, for native Linux games.
            "linuxhome" if cfg!(target_os = "linux") => home?,
            "linuxxdgdatahome" if cfg!(target_os = "linux") => base.as_ref()?.data_dir().to_path_buf(),
            "linuxxdgconfighome" if cfg!(target_os = "linux") => base.as_ref()?.config_dir().to_path_buf(),
            "linuxxdgcachehome" if cfg!(target_os = "linux") => base.as_ref()?.cache_dir().to_path_buf(),
            // Steam's macOS roots.
            "machome" if cfg!(target_os = "macos") => home?,
            "macappsupport" if cfg!(target_os = "macos") => base.as_ref()?.data_dir().to_path_buf(),
            "macdocuments" if cfg!(target_os = "macos") => user.as_ref()?.document_dir()?.to_path_buf(),
            "macdesktop" if cfg!(target_os = "macos") => user.as_ref()?.desktop_dir()?.to_path_buf(),
            "maccaches" if cfg!(target_os = "macos") => base.as_ref()?.cache_dir().to_path_buf(),
            _ => return None,
        })
    }

    /// Steam's placeholders in Auto-Cloud paths.
    fn expand(&self, path: &str) -> String {
        path.replace("{64BitSteamID}", &self.steam_id.to_string()).replace("{Steam3AccountID}", &self.account().to_string())
    }

    fn resolve_cloud_target(&self, name: &str) -> Option<(PathBuf, Vec<String>)> {
        if name.is_empty() || name.contains('\0') {
            return None;
        }
        if let Some(rest) = name.strip_prefix('%') {
            let end = rest.find('%')?;
            let raw_root = &rest[..end];
            let after_root = &rest[end + 1..];
            if raw_root.is_empty() {
                return None;
            }
            let cfg = self.config.as_ref()?;
            if cfg.save_files.is_empty() {
                return None;
            }
            cfg.save_files.iter().find_map(|rule| self.matches_save_rule(raw_root, after_root, rule))
        } else {
            let segs = safe_rel_segments(name)?;
            Some((self.remote_dir(), segs))
        }
    }

    fn effective_root_and_sub(&self, root: &str, sub: &str) -> Option<(PathBuf, String)> {
        if self.prefix_user.is_none()
            && let Some(ro) = self.config.as_ref().and_then(|c| {
                c.root_overrides
                    .iter()
                    .find(|ro| override_matches_current_os(ro) && canonical_root(&ro.root).eq_ignore_ascii_case(&canonical_root(root)))
            })
        {
            let base = self.root_dir(&ro.use_instead)?;
            return Some((base, self.apply_override_path(ro, sub)));
        }
        let base = self.root_dir(root)?;
        Some((base, rule_dir(sub)))
    }

    fn apply_override_path(&self, ro: &model::RootOverride, sub: &str) -> String {
        let mut cur = rule_dir(sub);
        for pt in &ro.path_transforms {
            let find = rule_dir(&self.expand(&pt.find));
            let replace = rule_dir(&self.expand(&pt.replace));
            if find.is_empty() {
                cur = if cur.is_empty() {
                    replace
                } else if replace.is_empty() {
                    cur
                } else {
                    format!("{replace}/{cur}")
                };
                break;
            }
            if cur.eq_ignore_ascii_case(&find) {
                cur = replace;
                break;
            }
            if cur.len() > find.len()
                && cur.is_char_boundary(find.len())
                && cur[..find.len()].eq_ignore_ascii_case(&find)
                && cur.as_bytes()[find.len()] == b'/'
            {
                let rest = &cur[find.len() + 1..];
                cur = if replace.is_empty() { rest.to_string() } else { format!("{replace}/{rest}") };
                break;
            }
        }
        let add = rule_dir(&self.expand(&ro.add_path));
        if !add.is_empty() {
            cur = if cur.is_empty() { add } else { format!("{add}/{cur}") };
        }
        cur
    }

    fn matches_save_rule(&self, raw_root: &str, after_root: &str, rule: &model::SaveRule) -> Option<(PathBuf, Vec<String>)> {
        if !canonical_root(raw_root).eq_ignore_ascii_case(&canonical_root(&rule.root)) {
            return None;
        }
        safe_rel_segments(after_root)?;
        let segs = safe_rel_segments(&self.expand(after_root))?;
        let rule_sub = rule_dir(&self.expand(&rule.path));
        let rule_segs = if rule_sub.is_empty() { Vec::new() } else { safe_rel_segments(&rule_sub)? };
        let file_dir = &segs[..segs.len() - 1];
        let file_name = &segs[segs.len() - 1];
        if file_dir.len() < rule_segs.len() {
            return None;
        }
        if !rule.recursive && file_dir.len() != rule_segs.len() {
            return None;
        }
        if !file_dir[..rule_segs.len()].iter().zip(&rule_segs).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
            return None;
        }
        if !glob(&rule.pattern, file_name) {
            return None;
        }
        let (base, disk_sub) = self.effective_root_and_sub(&rule.root, &rule_sub)?;
        let mut out_segs = if disk_sub.is_empty() { Vec::new() } else { safe_rel_segments(&disk_sub)? };
        out_segs.extend_from_slice(&segs[rule_segs.len()..]);
        Some((base, out_segs))
    }

    /// Local file for a cloud name ("%Root%dir/file" or a plain API name),
    /// enforcing active `SaveRule`s and rejecting traversal or symlinks.
    pub fn local_path(&self, name: &str) -> Option<PathBuf> {
        let (base, segs) = self.resolve_cloud_target(name)?;
        resolve_under_root(&base, &segs)
    }

    /// Where a cloud file goes on this PC, or why it has no place here.
    fn locate(&self, name: &str) -> Place {
        let Some((base, segs)) = self.resolve_cloud_target(name) else { return Place::Elsewhere };
        match resolve_under_root(&base, &segs) {
            Some(p) => Place::File(p),
            None => Place::Blocked(blocking_folder(&base, &segs)),
        }
    }

    /// Files on this PC that belong in the cloud: everything in the API
    /// folder plus files matching the Auto-Cloud rules. Cloud name -> path.
    /// Folders that can't be looked into, and links, which aren't followed,
    /// are added to `blocked`: their files
    /// are unknown, not gone.
    fn scan_local(&self, blocked: &mut BTreeSet<PathBuf>) -> BTreeMap<String, PathBuf> {
        let mut out = BTreeMap::new();
        let remote = self.remote_dir();
        for file in walk(&remote, true, "*", blocked) {
            if let Ok(rel) = file.strip_prefix(&remote) {
                out.insert(slashes(rel), file);
            }
        }
        for rule in self.config.iter().flat_map(|c| c.save_files.iter()) {
            let sub = self.expand(&rule_dir(&rule.path));
            let Some((base, disk_sub)) = self.effective_root_and_sub(&rule.root, &sub) else { continue };
            let dir = join(&base, &disk_sub);
            for file in walk(&dir, rule.recursive, &rule.pattern, blocked) {
                let Ok(rel) = file.strip_prefix(&dir) else { continue };
                let mut name = format!("%{}%", canonical_root(&rule.root));
                if !sub.is_empty() {
                    name.push_str(&rule_dir(&rule.path));
                    name.push('/');
                }
                name.push_str(&slashes(rel));
                out.insert(name, file);
            }
        }
        out
    }
}

enum Place {
    File(PathBuf),
    /// Behind this folder, which is a link or can't be read.
    Blocked(PathBuf),
    /// Another system's folder, or no longer covered by the game's rules.
    Elsewhere,
}

fn override_matches_current_os(ro: &model::RootOverride) -> bool {
    let os = ro.os.trim().to_ascii_lowercase();
    if os.is_empty() {
        return true;
    }
    let same = if cfg!(target_os = "linux") {
        os == "linux"
    } else if cfg!(target_os = "macos") {
        os == "macos" || os == "osx"
    } else {
        os == "windows"
    };
    match ro.os_compare.trim() {
        "" | "=" => same,
        "!=" => !same,
        _ => false,
    }
}

/// An Auto-Cloud rule's folder with forward slashes and no slash at either
/// end: `KnightsEnd\Saved\SaveGames\` -> `KnightsEnd/Saved/SaveGames`.
/// (Trimming before converting left a trailing `\`, so files were named
/// `SaveGames//file.sav` in the cloud instead of Steam's `SaveGames/file.sav`.)
fn rule_dir(path: &str) -> String {
    path.replace('\\', "/").trim_matches('/').to_string()
}

fn join(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for part in rel.split(['/', '\\']).filter(|s| !s.is_empty() && *s != "." && *s != "..") {
        p.push(part);
    }
    p
}

fn slashes(p: &Path) -> String {
    p.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")
}

/// A symlink or junction, which saves are never synced through. On Windows
/// the standard library says so for every reparse point that stands for
/// another path (its tag's "name surrogate" bit), but not for the ones
/// OneDrive puts on the folders it keeps: those are ordinary folders.
fn is_link(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn is_windows_reserved(seg: &str) -> bool {
    let stem = seg.split('.').next().unwrap_or("");
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return true;
    }
    if stem.len() > 3
        && stem.is_char_boundary(3)
        && (stem[..3].eq_ignore_ascii_case("COM") || stem[..3].eq_ignore_ascii_case("LPT"))
        && matches!(&stem[3..], "\u{00b9}" | "\u{00b2}" | "\u{00b3}")
    {
        return true;
    }
    false
}

fn is_valid_cloud_segment(seg: &str) -> bool {
    if seg.is_empty() || seg == "." || seg == ".." || seg.ends_with('.') || seg.ends_with(' ') {
        return false;
    }
    if seg.contains(['/', '\\', ':', '\0']) || seg.chars().any(|c| (c as u32) < 0x20) {
        return false;
    }
    if seg.to_ascii_lowercase().ends_with(".sircloud") || is_windows_reserved(seg) {
        return false;
    }
    let mut comps = Path::new(seg).components();
    matches!((comps.next(), comps.next()), (Some(Component::Normal(s)), None) if !s.is_empty())
}

fn safe_rel_segments(rel: &str) -> Option<Vec<String>> {
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    let norm = rel.replace('\\', "/");
    let mut out = Vec::new();
    for seg in norm.split('/') {
        if !is_valid_cloud_segment(seg) {
            return None;
        }
        out.push(seg.to_string());
    }
    (!out.is_empty()).then_some(out)
}

fn resolve_under_root(base: &Path, segs: &[String]) -> Option<PathBuf> {
    if segs.is_empty() {
        return None;
    }
    match std::fs::symlink_metadata(base) {
        Ok(m) if is_link(&m) || !m.is_dir() => return None,
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    let mut cur = base.to_path_buf();
    for (idx, seg) in segs.iter().enumerate() {
        cur.push(seg);
        let is_last = idx + 1 == segs.len();
        match std::fs::symlink_metadata(&cur) {
            Ok(m) => {
                if is_link(&m) {
                    return None;
                }
                if !is_last && !m.is_dir() {
                    return None;
                }
                if is_last && m.is_dir() {
                    return None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                for rest in &segs[idx + 1..] {
                    cur.push(rest);
                }
                break;
            }
            Err(_) => return None,
        }
    }
    Some(cur)
}

/// The part of a path `resolve_under_root` refused.
fn blocking_folder(base: &Path, segs: &[String]) -> PathBuf {
    let mut cur = base.to_path_buf();
    for seg in segs {
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if !is_link(&m) && m.is_dir() => cur.push(seg),
            _ => break,
        }
    }
    cur
}

fn prepare_parent_under_root(base: &Path, segs: &[String]) -> Result<PathBuf, String> {
    if segs.is_empty() {
        return Err("empty cloud path".into());
    }
    std::fs::create_dir_all(base).map_err(|e| e.to_string())?;
    let base_meta = std::fs::symlink_metadata(base).map_err(|e| e.to_string())?;
    if is_link(&base_meta) || !base_meta.is_dir() {
        return Err("refusing symlink save root".into());
    }
    let mut cur = base.to_path_buf();
    for seg in &segs[..segs.len() - 1] {
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) => {
                if is_link(&m) || !m.is_dir() {
                    return Err("refusing symlink or non-directory component in cloud path".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur).map_err(|e| e.to_string())?;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    cur.push(&segs[segs.len() - 1]);
    if let Ok(m) = std::fs::symlink_metadata(&cur)
        && (is_link(&m) || m.is_dir())
    {
        return Err("refusing symlink or directory cloud target".into());
    }
    Ok(cur)
}

fn cloud_temp(parent: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new().prefix(".aurora-").suffix(".sircloud").tempfile_in(parent)
}

/// Steam's spelling of root names in cloud file names.
fn canonical_root(root: &str) -> String {
    match root.trim_matches('%').to_lowercase().as_str() {
        "gameinstall" => "GameInstall".into(),
        "steamclouddocuments" => "SteamCloudDocuments".into(),
        "winmydocuments" => "WinMyDocuments".into(),
        "winappdatalocal" => "WinAppDataLocal".into(),
        "winappdataroaming" => "WinAppDataRoaming".into(),
        "winappdatalocallow" => "WinAppDataLocalLow".into(),
        "winsavedgames" => "WinSavedGames".into(),
        "winpictures" => "WinPictures".into(),
        "winvideos" => "WinVideos".into(),
        "winmusic" => "WinMusic".into(),
        "linuxhome" => "LinuxHome".into(),
        "linuxxdgdatahome" => "LinuxXdgDataHome".into(),
        "linuxxdgconfighome" => "LinuxXdgConfigHome".into(),
        "linuxxdgcachehome" => "LinuxXdgCacheHome".into(),
        "machome" => "MacHome".into(),
        "macappsupport" => "MacAppSupport".into(),
        "macdocuments" => "MacDocuments".into(),
        "macdesktop" => "MacDesktop".into(),
        "maccaches" => "MacCaches".into(),
        _ => root.trim_matches('%').to_string(),
    }
}

/// The files under `dir` whose name matches `pattern`.
fn walk(dir: &Path, recursive: bool, pattern: &str, blocked: &mut BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let entries = match std::fs::symlink_metadata(dir) {
        Ok(m) if is_link(&m) => {
            blocked.insert(dir.to_path_buf());
            return out;
        }
        Ok(m) if !m.is_dir() => return out,
        Ok(_) => std::fs::read_dir(dir),
        Err(e) => Err(e),
    };
    let entries = match entries {
        Ok(entries) => entries,
        Err(e) => {
            if !matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) {
                tracing::warn!("Steam Cloud can't read {}: {e}", dir.display());
                blocked.insert(dir.to_path_buf());
            }
            return out;
        }
    };
    for e in entries.flatten() {
        let p = e.path();
        let Ok(em) = std::fs::symlink_metadata(&p) else { continue };
        let matches = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| glob(pattern, n));
        if is_link(&em) {
            // Only what would have been synced; a target that is gone (a disk
            // that isn't connected) can have been either.
            let missed = match std::fs::metadata(&p) {
                Ok(target) if target.is_dir() => recursive,
                Ok(_) => matches,
                Err(_) => recursive || matches,
            };
            if missed {
                blocked.insert(p);
            }
            continue;
        }
        if em.is_dir() {
            if recursive {
                out.extend(walk(&p, true, pattern, blocked));
            }
        } else if em.is_file() && matches {
            out.push(p);
        }
    }
    out
}

/// `*` and `?` wildcards, case-insensitive (Windows file names).
pub fn glob(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    let (mut star, mut match_ni) = (None, 0usize);

    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi].eq_ignore_ascii_case(&n[ni])) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            match_ni = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            match_ni += 1;
            ni = match_ni;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod glob_tests {
    #[test]
    fn glob_pathological_wildcards_finish_linearly() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let pat = format!("{}*b", "*a".repeat(30));
            let no_match = super::glob(&pat, &"a".repeat(40));
            let yes_match = super::glob(&pat, &format!("{}b", "a".repeat(40)));
            let _ = tx.send((no_match, yes_match));
        });
        let (no_match, yes_match) = rx
            .recv_timeout(std::time::Duration::from_millis(200))
            .expect("glob exhibited exponential backtracking");
        assert!(!no_match);
        assert!(yes_match);

        assert!(super::glob("***", ""));
        assert!(!super::glob("*?", ""));
        assert!(super::glob("a*b?c", "AxxBzc"));
        assert!(!super::glob("a*b?c", "AxxBc"));
        assert!(super::glob("save*.dat", "SAVE_01.DAT"));
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn sha1(data: &[u8]) -> Vec<u8> {
    Sha1::digest(data).to_vec()
}

fn mtime(p: &Path) -> u64 {
    std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// What each file was at the last successful sync (cloud name -> sha1 hex).
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Snapshot {
    files: BTreeMap<String, String>,
    /// Files that weren't on this PC when the game was last started, although
    /// they had been synced before (a new Proton prefix, a folder that can't
    /// be read, a failed download). Whatever the game saved instead doesn't
    /// build on the cloud's copy, so it must not replace it unasked.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    unseen: BTreeSet<String>,
}

impl Snapshot {
    /// The file at the last sync, as far as this PC's copy comes from it.
    fn last(&self, name: &str, in_cloud: bool) -> Option<&str> {
        if in_cloud && self.unseen.contains(name) {
            return None;
        }
        self.files.get(name).map(String::as_str)
    }

    fn synced(&mut self, name: &str, sha: String) {
        self.unseen.remove(name);
        self.files.insert(name.to_string(), sha);
    }

    /// Note which synced files the game is about to start without.
    fn note_missing(&mut self, t: &Target) -> bool {
        let mut missing: Vec<&String> = self
            .files
            .keys()
            .filter(|n| !self.unseen.contains(*n) && !t.local_path(n).is_some_and(|p| p.is_file()))
            .collect();
        if !missing.is_empty() {
            let here = t.scan_local(&mut BTreeSet::new());
            missing.retain(|n| !here.contains_key(*n));
        }
        let missing: Vec<String> = missing.into_iter().cloned().collect();
        let any = !missing.is_empty();
        self.unseen.extend(missing);
        any
    }
}

/// Called right before a game starts, synced or not (offline, cloud turned
/// off, "Play without syncing"): remember the saves it won't see, so an
/// upload after it closes asks instead of replacing them.
pub fn note_launch(t: &Target) {
    let mut snap = load_snapshot(t);
    if snap.note_missing(t) {
        tracing::info!("game {} starts without {} saves that Steam Cloud has", t.app_id, snap.unseen.len());
        save_snapshot(t, &snap);
    }
}

fn snapshot_path(t: &Target) -> PathBuf {
    crate::store::config_dir().join("cloud").join(t.account().to_string()).join(format!("{}.json", t.app_id))
}

fn load_snapshot(t: &Target) -> Snapshot {
    let snap: Snapshot = std::fs::read_to_string(snapshot_path(t)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    // Older records may hold `dir//file` names (see `rule_dir`); the clean
    // name wins when both are there.
    let mut files = BTreeMap::new();
    for (k, v) in snap.files.iter().filter(|(k, _)| clean_name(k) != **k) {
        files.insert(clean_name(k), v.clone());
    }
    for (k, v) in snap.files.into_iter().filter(|(k, _)| clean_name(k) == *k) {
        files.insert(k, v);
    }
    Snapshot { files, unseen: snap.unseen }
}

/// A cloud file name with doubled slashes collapsed (`dir//file` -> `dir/file`),
/// so files stored under the old names match the ones on this PC.
fn clean_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c == '/' && out.ends_with('/') {
            continue;
        }
        out.push(c);
    }
    out
}

fn save_snapshot(t: &Target, s: &Snapshot) {
    let p = snapshot_path(t);
    if let Ok(text) = serde_json::to_string_pretty(s) {
        let _ = crate::store::write_private(&p, text.as_bytes());
    }
}

/// Copy a local file aside before it's replaced. Kept per app and time.
fn backup(t: &Target, name: &str, path: &Path, stamp: u64) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if is_link(&m) || !m.is_file() => {
            return Err("refusing to back up symlink or non-regular file".into());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    }
    let dir = backups_dir(t.app_id).join(stamp.to_string());
    backup_into(&dir, name, path)
}

fn backup_into(dir: &Path, name: &str, path: &Path) -> Result<(), String> {
    let segs = safe_rel_segments(&clean_name(name)).ok_or("invalid cloud backup path")?;
    crate::store::ensure_private_dir(dir).map_err(|e| e.to_string())?;
    let dest = prepare_parent_under_root(dir, &segs)?;
    crate::store::copy_private(path, &dest).map_err(|e| e.to_string())
}

pub fn backups_dir(app_id: AppId) -> PathBuf {
    crate::store::config_dir().join("cloud-backups").join(app_id.to_string())
}

struct RemoteFile {
    /// The name as stored in the cloud (may differ from the clean key).
    raw: String,
    sha: String,
    time: u64,
    size: u64,
}

/// One planned action for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    Same,
    Download,
    Upload,
    Conflict,
    /// Only in the cloud's history (deleted there); leave it.
    Skip,
}

fn decide(local: Option<&str>, remote: Option<&str>, last: Option<&str>) -> Plan {
    match (local, remote) {
        (None, Some(_)) => Plan::Download,
        (Some(_), None) if last.is_some() => Plan::Skip,
        (Some(_), None) => Plan::Upload,
        (Some(l), Some(r)) if l == r => Plan::Same,
        (Some(l), Some(r)) => match last {
            Some(s) if s == l => Plan::Download,
            Some(s) if s == r => Plan::Upload,
            _ => Plan::Conflict,
        },
        (None, None) => Plan::Skip,
    }
}

fn hash_local(path: &Path) -> std::io::Result<(String, u64)> {
    let mut hasher = Sha1::new();
    let size = std::io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok((hex(&hasher.finalize()), size))
}

fn read_for_upload(path: &Path, expected: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let sha = sha1(&data);
    if hex(&sha) != expected {
        return Err("save changed during sync".into());
    }
    if data.len() > u32::MAX as usize {
        return Err("save exceeds Steam upload size limit".into());
    }
    Ok((data, sha))
}

/// Run a sync. `keep_local` / `keep_cloud` resolve earlier conflicts.
pub async fn sync(conn: &Connection, t: &Target, mode: Mode, keep_local: &[String], keep_cloud: &[String]) -> CloudReport {
    let mut report = CloudReport { app_id: t.app_id, look_only: mode == Mode::Check, finished: now(), quota_bytes: t.config.as_ref().map(|c| c.quota).unwrap_or(0), ..Default::default() };
    // What's in the cloud.
    let list: CCloudGetAppFileChangelistResponse = match conn
        .call("Cloud.GetAppFileChangelist#1", &CCloudGetAppFileChangelistRequest { appid: Some(t.app_id), synced_change_number: Some(0) })
        .await
    {
        Ok(r) => r,
        Err(e) => {
            report.errors.push((String::new(), format!("Couldn't reach Steam Cloud: {e}")));
            return report;
        }
    };
    let mut remote: HashMap<String, RemoteFile> = HashMap::new();
    for f in &list.files {
        if f.persist_state() != ECloudStoragePersistState::KECloudStoragePersistStatePersisted {
            continue;
        }
        let prefix = f.path_prefix_index.and_then(|i| list.path_prefixes.get(i as usize)).cloned().unwrap_or_default();
        let name = format!("{prefix}{}", f.file_name());
        report.cloud_bytes += f.raw_file_size() as u64;
        let key = clean_name(&name);
        // A file under its clean name beats one under an old `//` name.
        if remote.get(&key).is_some_and(|r| r.raw == key) {
            continue;
        }
        remote.insert(key, RemoteFile { raw: name, sha: hex(f.sha_file()), time: f.time_stamp(), size: f.raw_file_size() as u64 });
    }
    report.cloud_files = remote.len() as u32;
    report.files = remote.iter().map(|(name, r)| model::CloudFile { raw: r.raw.clone(), name: name.clone(), size: r.size, time: r.time }).collect();
    report.files.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    if let Ok(q) = conn.call::<_, CCloudClientGetAppQuotaUsageResponse>("Cloud.ClientGetAppQuotaUsage#1", &CCloudClientGetAppQuotaUsageRequest { appid: Some(t.app_id) }).await {
        if q.max_num_bytes() > 0 {
            report.quota_bytes = q.max_num_bytes();
        }
        report.cloud_bytes = report.cloud_bytes.max(q.existing_bytes());
    }

    // What's on this PC.
    let mut blocked = BTreeSet::new();
    let mut local: BTreeMap<String, PathBuf> = t.scan_local(&mut blocked);
    for name in remote.keys() {
        if !local.contains_key(name) {
            match t.locate(name) {
                Place::File(p) => {
                    local.insert(name.clone(), p);
                }
                Place::Blocked(folder) => {
                    blocked.insert(folder);
                }
                Place::Elsewhere => report.skipped += 1,
            }
        }
    }
    report.blocked = blocked.iter().map(|p| p.display().to_string()).collect();
    let mut snap = load_snapshot(t);
    let stamp = now();
    let mut uploads: Vec<(String, PathBuf, String)> = Vec::new();

    for (name, path) in &local {
        let input = path.clone();
        let hashed = tokio::task::spawn_blocking(move || hash_local(&input)).await;
        let (local_sha, local_size) = match hashed.map_err(std::io::Error::other).and_then(|result| result) {
            Ok((sha, size)) => (Some(sha), size),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, 0),
            Err(e) => {
                report.errors.push((name.clone(), e.to_string()));
                continue;
            }
        };
        let r = remote.get(name);
        let mut plan = decide(local_sha.as_deref(), r.map(|r| r.sha.as_str()), snap.last(name, r.is_some()));
        if plan == Plan::Conflict {
            if keep_local.contains(name) {
                plan = Plan::Upload;
            } else if keep_cloud.contains(name) {
                plan = Plan::Download;
            }
        }
        match plan {
            Plan::Same => {
                report.up_to_date += 1;
                if let Some(sha) = local_sha {
                    snap.synced(name, sha);
                }
            }
            Plan::Skip => {}
            Plan::Conflict => {
                let r = r.expect("conflict needs a cloud file");
                report.conflicts.push(CloudConflict { name: name.clone(), local_time: mtime(path), cloud_time: r.time, local_size: local_size, cloud_size: r.size });
            }
            Plan::Download if matches!(mode, Mode::Download | Mode::Sync) => match download(conn, t, r.map(|r| r.raw.as_str()).unwrap_or(name), path, stamp).await {
                Ok(sha) => {
                    report.downloaded += 1;
                    snap.synced(name, sha);
                }
                Err(e) => report.errors.push((name.clone(), e)),
            },
            Plan::Upload if matches!(mode, Mode::Upload | Mode::Sync) => {
                if let Some(sha) = local_sha {
                    uploads.push((name.clone(), path.clone(), sha));
                }
            }
            // Check mode, or the other direction: just count.
            Plan::Download | Plan::Upload => {}
        }
    }
    if !uploads.is_empty() {
        match upload(conn, t, &uploads).await {
            Ok(done) => {
                for (name, sha) in done {
                    report.uploaded += 1;
                    snap.synced(&name, sha);
                }
            }
            Err(e) => report.errors.push((String::new(), e)),
        }
    }
    if mode != Mode::Check {
        save_snapshot(t, &snap);
    }
    report.finished = now();
    report
}

async fn bounded_body(mut response: reqwest::Response, limit: u64) -> Result<Vec<u8>, String> {
    if response.content_length().is_some_and(|length| length > limit) {
        return Err("Steam Cloud download exceeds size limit".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if chunk.len() as u64 > limit - bytes.len() as u64 {
            return Err("Steam Cloud download exceeds size limit".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Fetch one file from the cloud into place (backing up what was there).
async fn download(conn: &Connection, t: &Target, name: &str, path: &Path, stamp: u64) -> Result<String, String> {
    let clean = clean_name(name);
    let (base, segs) = t.resolve_cloud_target(&clean).ok_or_else(|| "Cloud file is not allowed by save rules".to_string())?;
    let expected = resolve_under_root(&base, &segs).ok_or_else(|| "Cloud file path traverses a symlink".to_string())?;
    if expected != path {
        return Err("Cloud file target path mismatch".into());
    }
    let r: CCloudClientFileDownloadResponse = conn
        .call("Cloud.ClientFileDownload#1", &CCloudClientFileDownloadRequest { appid: Some(t.app_id), filename: Some(name.to_string()), ..Default::default() })
        .await
        .map_err(|e| e.to_string())?;
    if r.encrypted() {
        return Err("This file is encrypted by Steam and can only be synced by the official client".into());
    }
    if r.sha_file().len() != 20 {
        return Err("Steam Cloud file is missing a 20-byte SHA-1 checksum".into());
    }
    let url = cloud_https_url(r.use_https(), r.url_host(), r.url_path())?;
    let mut req = http().get(url);
    for h in &r.request_headers {
        req = req.header(h.name(), h.value());
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    if resp.url().scheme() != "https" {
        return Err("Refusing non-HTTPS Steam Cloud redirect".into());
    }
    if !resp.status().is_success() {
        return Err(format!("Steam Cloud answered {}", resp.status()));
    }
    let raw = bounded_body(resp, MAX_CLOUD_UNCOMPRESSED_BYTES).await?;
    let (data, sha) = verify_cloud_download_bytes(&r, raw)?;
    backup(t, name, path, stamp)?;
    let verified = prepare_parent_under_root(&base, &segs)?;
    let mut tmp = cloud_temp(verified.parent().ok_or("missing cloud target parent")?).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut tmp, &data).map_err(|e| e.to_string())?;
    if let Ok(m) = std::fs::symlink_metadata(&verified)
        && (is_link(&m) || m.is_dir())
    {
        return Err("refusing symlink cloud target".into());
    }
    tmp.persist(&verified).map_err(|e| e.to_string())?;
    if r.time_stamp() > 0 {
        if let Ok(f) = std::fs::File::options().write(true).open(&verified) {
            let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(r.time_stamp()));
        }
    }
    Ok(hex(&sha))
}

/// Delete files from the game's cloud, by the names Steam stores them
/// under (`CloudFile::raw`). Copies on this PC stay, and aren't uploaded
/// again: the last-sync record still knows them, so the next sync treats
/// them as deleted in the cloud on purpose. Returns the names deleted.
pub async fn delete(conn: &Connection, t: &Target, names: &[String]) -> Result<Vec<String>, String> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let machine = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Aurora".into());
    let batch: CCloudBeginAppUploadBatchResponse = conn
        .call(
            "Cloud.BeginAppUploadBatch#1",
            &CCloudBeginAppUploadBatchRequest {
                appid: Some(t.app_id),
                machine_name: Some(machine),
                files_to_upload: Vec::new(),
                files_to_delete: names.to_vec(),
                client_id: Some(now()),
                app_build_id: Some(0),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    let mut done = Vec::new();
    let mut failed = Vec::new();
    for name in names {
        let r = conn
            .call::<_, CCloudClientDeleteFileResponse>(
                "Cloud.ClientDeleteFile#1",
                &CCloudClientDeleteFileRequest { appid: Some(t.app_id), filename: Some(name.clone()), is_explicit_delete: Some(true), upload_batch_id: batch.batch_id },
            )
            .await;
        match r {
            Ok(_) => done.push(name.clone()),
            Err(e) => failed.push(format!("{name}: {e}")),
        }
    }
    let completion = conn
        .call::<_, CCloudCompleteAppUploadBatchResponse>(
            "Cloud.CompleteAppUploadBatchBlocking#1",
            &CCloudCompleteAppUploadBatchRequest { appid: Some(t.app_id), batch_id: batch.batch_id, batch_eresult: Some(if failed.is_empty() { 1 } else { 2 }) },
        )
        .await;
    finish_batch(done, failed, completion.map(|_| ()).map_err(|e| e.to_string()))
}

fn finish_batch<T>(done: Vec<T>, mut errors: Vec<String>, completion: Result<(), String>) -> Result<Vec<T>, String> {
    if let Err(e) = completion {
        errors.push(format!("completing cloud batch: {e}"));
    }
    if errors.is_empty() { Ok(done) } else { Err(errors.join("; ")) }
}

/// Send changed files up in one batch. Returns (name, sha) of each sent file.
async fn upload(conn: &Connection, t: &Target, files: &[(String, PathBuf, String)]) -> Result<Vec<(String, String)>, String> {
    let machine = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Aurora".into());
    let batch: CCloudBeginAppUploadBatchResponse = conn
        .call(
            "Cloud.BeginAppUploadBatch#1",
            &CCloudBeginAppUploadBatchRequest {
                appid: Some(t.app_id),
                machine_name: Some(machine),
                files_to_upload: files.iter().map(|f| f.0.clone()).collect(),
                files_to_delete: Vec::new(),
                client_id: Some(now()),
                app_build_id: Some(0),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    let mut done = Vec::new();
    let mut failed = Vec::new();
    for (name, path, expected) in files {
        let (input, hash) = (path.clone(), expected.clone());
        let read = tokio::task::spawn_blocking(move || read_for_upload(&input, &hash)).await;
        let (data, sha) = match read.map_err(|e| e.to_string()).and_then(|r| r) {
            Ok(file) => file,
            Err(e) => {
                failed.push(format!("{name}: {e}"));
                continue;
            }
        };
        let begin: Result<CCloudClientBeginFileUploadResponse, _> = conn
            .call(
                "Cloud.ClientBeginFileUpload#1",
                &CCloudClientBeginFileUploadRequest {
                    appid: Some(t.app_id),
                    file_size: Some(data.len() as u32),
                    raw_file_size: Some(data.len() as u32),
                    file_sha: Some(sha.clone()),
                    time_stamp: Some(mtime(path)),
                    filename: Some(name.clone()),
                    cell_id: Some(t.cell_id),
                    can_encrypt: Some(false),
                    is_shared_file: Some(false),
                    upload_batch_id: batch.batch_id,
                    ..Default::default()
                },
            )
            .await;
        let ok = match begin {
            Ok(b) => send_blocks(&b, &data).await,
            Err(e) => Err(e.to_string()),
        };
        let commit: Result<CCloudClientCommitFileUploadResponse, _> = conn
            .call(
                "Cloud.ClientCommitFileUpload#1",
                &CCloudClientCommitFileUploadRequest { transfer_succeeded: Some(ok.is_ok()), appid: Some(t.app_id), file_sha: Some(sha.clone()), filename: Some(name.clone()) },
            )
            .await;
        match (ok, commit) {
            (Ok(()), Ok(c)) if c.file_committed() => done.push((name.clone(), hex(&sha))),
            (Err(e), _) => failed.push(format!("{name}: {e}")),
            (_, Err(e)) => failed.push(format!("{name}: {e}")),
            _ => failed.push(format!("{name}: Steam didn't accept the file")),
        }
    }
    let completion = conn
        .call::<_, CCloudCompleteAppUploadBatchResponse>(
            "Cloud.CompleteAppUploadBatchBlocking#1",
            &CCloudCompleteAppUploadBatchRequest { appid: Some(t.app_id), batch_id: batch.batch_id, batch_eresult: Some(if failed.is_empty() { 1 } else { 2 }) },
        )
        .await;
    finish_batch(done, failed, completion.map(|_| ()).map_err(|e| e.to_string()))
}

/// Upload a single shared file (e.g. Workshop content or preview image) via Steam Cloud.
pub(crate) async fn upload_shared_file(conn: &Connection, app_id: AppId, cell_id: u32, name: &str, data: &[u8]) -> Result<(), String> {
    if data.len() as u64 > MAX_CLOUD_UNCOMPRESSED_BYTES {
        return Err("file exceeds maximum upload size".into());
    }
    let sha = sha1(data);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let begin: CCloudClientBeginFileUploadResponse = conn
        .call(
            "Cloud.ClientBeginFileUpload#1",
            &CCloudClientBeginFileUploadRequest {
                appid: Some(app_id),
                file_size: Some(data.len() as u32),
                raw_file_size: Some(data.len() as u32),
                file_sha: Some(sha.clone()),
                time_stamp: Some(now),
                filename: Some(name.to_string()),
                cell_id: Some(cell_id),
                can_encrypt: Some(false),
                is_shared_file: Some(true),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    let ok = send_blocks(&begin, data).await;
    let commit: Result<CCloudClientCommitFileUploadResponse, _> = conn
        .call(
            "Cloud.ClientCommitFileUpload#1",
            &CCloudClientCommitFileUploadRequest {
                transfer_succeeded: Some(ok.is_ok()),
                appid: Some(app_id),
                file_sha: Some(sha),
                filename: Some(name.to_string()),
            },
        )
        .await;
    match (ok, commit) {
        (Ok(()), Ok(c)) if c.file_committed() => Ok(()),
        (Err(e), _) => Err(e),
        (_, Err(e)) => Err(e.to_string()),
        _ => Err("Steam didn't commit the uploaded file".into()),
    }
}

const MAX_CLOUD_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

fn is_valid_cloud_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 255 {
        return false;
    }
    if !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-')) {
        return false;
    }
    let name = match host.split_once(':') {
        Some((h, port)) => {
            if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            if port.parse::<u16>().ok().is_none_or(|p| p == 0) {
                return false;
            }
            h
        }
        None => host,
    };
    if name.is_empty() || name.starts_with('.') || name.ends_with('.') || name.contains("..") {
        return false;
    }
    name.split('.').all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'))
}

fn cloud_https_url(use_https: bool, host: &str, path: &str) -> Result<reqwest::Url, String> {
    if !use_https {
        return Err("Refusing insecure plaintext HTTP Steam Cloud transfer".into());
    }
    if !is_valid_cloud_host(host) {
        return Err("Invalid Steam Cloud host".into());
    }
    if !path.starts_with('/') || path.contains('\\') || path.chars().any(|c| c.is_control()) {
        return Err("Invalid Steam Cloud URL path".into());
    }
    let parsed = reqwest::Url::parse(&format!("https://{host}{path}")).map_err(|e| format!("Invalid Steam Cloud URL: {e}"))?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() || parsed.host_str().is_none_or(|h| h.is_empty()) {
        return Err("Invalid Steam Cloud HTTPS URL".into());
    }
    Ok(parsed)
}

fn verify_cloud_download_bytes(r: &CCloudClientFileDownloadResponse, mut data: Vec<u8>) -> Result<(Vec<u8>, Vec<u8>), String> {
    if r.sha_file().len() != 20 {
        return Err("Steam Cloud file is missing a 20-byte SHA-1 checksum".into());
    }
    // Compressed files come as a one-file ZIP.
    if r.file_size() != r.raw_file_size() && data.starts_with(b"PK") {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(data)).map_err(|e| e.to_string())?;
        let entry = zip.by_index(0).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(entry, MAX_CLOUD_UNCOMPRESSED_BYTES + 1), &mut out).map_err(|e| e.to_string())?;
        if out.len() as u64 > MAX_CLOUD_UNCOMPRESSED_BYTES {
            return Err("Decompressed Steam Cloud file exceeds size limit".into());
        }
        data = out;
    }
    let sha = sha1(&data);
    if sha.as_slice() != r.sha_file() {
        return Err("The downloaded file didn't match Steam's checksum".into());
    }
    Ok((data, sha))
}

/// Upload the file body to wherever Steam said, block by block.
async fn send_blocks(b: &CCloudClientBeginFileUploadResponse, data: &[u8]) -> Result<(), String> {
    for block in &b.block_requests {
        let url = cloud_https_url(block.use_https(), block.url_host(), block.url_path())?;
        // Steam's EHTTPMethod: 3 POST, 4 PUT.
        let mut req = match block.http_method() {
            3 => http().post(url),
            _ => http().put(url),
        };
        for h in &block.request_headers {
            req = req.header(h.name(), h.value());
        }
        let body = if !block.explicit_body_data().is_empty() {
            block.explicit_body_data().to_vec()
        } else {
            let start = block.block_offset() as usize;
            let end = start.saturating_add(block.block_length() as usize).min(data.len());
            data.get(start..end).ok_or("bad block range")?.to_vec()
        };
        let resp = req.body(body).send().await.map_err(|e| e.to_string())?;
        if resp.url().scheme() != "https" {
            return Err("Refusing non-HTTPS Steam Cloud upload redirect".into());
        }
        if !resp.status().is_success() {
            return Err(format!("upload answered {}", resp.status()));
        }
    }
    Ok(())
}

fn http() -> &'static reqwest::Client {
    static HTTP: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .https_only(true)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    attempt.error("too many redirects")
                } else if attempt.url().scheme() != "https" {
                    attempt.error("refusing non-HTTPS redirect")
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .unwrap_or_default()
    })
}

#[cfg(test)]
mod https_tests {
    use super::*;

    #[test]
    fn cloud_files_are_exclusive_and_uploads_detect_changed_content() {
        let root = tempfile::tempdir().unwrap();
        let a = cloud_temp(root.path()).unwrap();
        let b = cloud_temp(root.path()).unwrap();
        assert_ne!(a.path(), b.path());
        std::fs::write(a.path(), b"one").unwrap();
        let (sha, size) = hash_local(a.path()).unwrap();
        assert_eq!(size, 3);
        assert!(read_for_upload(a.path(), &sha).is_ok());
        backup_into(root.path(), "slots/a.sav", a.path()).unwrap();
        std::fs::write(a.path(), b"two").unwrap();
        assert!(read_for_upload(a.path(), &sha).is_err());
        backup_into(root.path(), "slots_a.sav", a.path()).unwrap();
        assert!(backup_into(root.path(), "slots/a.sav", a.path()).is_err());
        assert_eq!(std::fs::read(root.path().join("slots/a.sav")).unwrap(), b"one");
        assert_eq!(std::fs::read(root.path().join("slots_a.sav")).unwrap(), b"two");
    }

    #[test]
    fn partial_batch_and_completion_errors_reach_caller() {
        assert_eq!(finish_batch(vec![1], vec![], Ok(())).unwrap(), [1]);
        assert!(finish_batch(vec![1], vec!["missing save".into()], Ok(())).is_err());
        assert!(finish_batch(vec![1], vec![], Err("timeout".into())).is_err());
    }

    #[tokio::test]
    async fn download_caps_announced_and_chunked_bodies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (response, allowed) in [
            ("Content-Length: 4\r\n\r\n", false),
            ("Transfer-Encoding: chunked\r\n\r\n2\r\nab\r\n2\r\ncd\r\n0\r\n\r\n", false),
            ("Content-Length: 3\r\n\r\nabc", true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                assert!(stream.read(&mut [0; 4096]).await.unwrap() > 0);
                stream.write_all(format!("HTTP/1.1 200 OK\r\n{response}").as_bytes()).await.unwrap();
            });
            let response = reqwest::Client::builder().no_proxy().build().unwrap().get(format!("http://{addr}")).send().await.unwrap();
            let result = bounded_body(response, 3).await;
            if allowed {
                assert_eq!(result.unwrap(), b"abc");
            } else {
                assert!(result.unwrap_err().contains("size limit"));
            }
            server.await.unwrap();
        }
    }

    #[test]
    fn send_blocks_refuses_plaintext_http() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let hit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hit_srv = hit.clone();
            let srv = tokio::spawn(async move {
                if let Ok((mut sock, _)) = tokio::time::timeout(std::time::Duration::from_millis(250), listener.accept()).await.unwrap_or(Err(std::io::Error::other("timeout"))) {
                    hit_srv.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
                }
            });

            let resp = CCloudClientBeginFileUploadResponse {
                block_requests: vec![ClientCloudFileUploadBlockDetails {
                    url_host: Some(addr.to_string()),
                    url_path: Some("/upload".into()),
                    use_https: Some(false),
                    http_method: Some(4),
                    explicit_body_data: Some(b"secret-save".to_vec()),
                    request_headers: vec![client_cloud_file_upload_block_details::HttpHeaders {
                        name: Some("Authorization".into()),
                        value: Some("Bearer top-secret".into()),
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            };
            let res = send_blocks(&resp, b"secret-save").await;
            let _ = srv.await;

            assert!(res.is_err(), "send_blocks allowed use_https=false plaintext HTTP upload!");
            assert!(!hit.load(std::sync::atomic::Ordering::SeqCst), "send_blocks leaked Cloud headers over plaintext HTTP!");
        });
    }

    #[test]
    fn cloud_download_requires_https_and_mandatory_20_byte_sha1() {
        assert!(cloud_https_url(true, "steamcloud-usw2.storage.googleapis.com", "/upload/1").is_ok());
        assert!(cloud_https_url(false, "steamcloud-usw2.storage.googleapis.com", "/upload/1").is_err());
        assert!(cloud_https_url(true, "user@evil.com", "/upload/1").is_err());
        assert!(cloud_https_url(true, "evil.com/extra", "/upload/1").is_err());
        assert!(cloud_https_url(true, "steamcloud.local", "relative/path").is_err());

        let body = b"savegame-slot-1".to_vec();
        let good_sha = sha1(&body);

        let empty_sha_resp = CCloudClientFileDownloadResponse {
            file_size: Some(body.len() as u32),
            raw_file_size: Some(body.len() as u32),
            sha_file: Some(Vec::new()),
            use_https: Some(true),
            ..Default::default()
        };
        assert!(verify_cloud_download_bytes(&empty_sha_resp, body.clone()).is_err());

        let short_sha_resp = CCloudClientFileDownloadResponse {
            sha_file: Some(good_sha[..19].to_vec()),
            ..empty_sha_resp.clone()
        };
        assert!(verify_cloud_download_bytes(&short_sha_resp, body.clone()).is_err());

        let mut wrong_sha = good_sha.clone();
        wrong_sha[0] ^= 0xff;
        let mismatch_resp = CCloudClientFileDownloadResponse {
            sha_file: Some(wrong_sha),
            ..empty_sha_resp.clone()
        };
        assert!(verify_cloud_download_bytes(&mismatch_resp, body.clone()).is_err());

        let ok_resp = CCloudClientFileDownloadResponse {
            sha_file: Some(good_sha.clone()),
            ..empty_sha_resp
        };
        let (out_data, out_sha) = verify_cloud_download_bytes(&ok_resp, body.clone()).unwrap();
        assert_eq!(out_data, body);
        assert_eq!(out_sha, good_sha);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_double_slash_names_match() {
        assert_eq!(clean_name("%WinAppDataLocal%KnightsEnd/Saved/SaveGames//Save02.sav"), "%WinAppDataLocal%KnightsEnd/Saved/SaveGames/Save02.sav");
        assert_eq!(clean_name("profile.dat"), "profile.dat");
        assert_eq!(clean_name("a///b"), "a/b");
    }

    #[test]
    fn rule_folders_have_single_slashes() {
        assert_eq!(rule_dir(r"KnightsEnd\Saved\SaveGames\"), "KnightsEnd/Saved/SaveGames");
        assert_eq!(rule_dir("/Saves/"), "Saves");
        assert_eq!(rule_dir(""), "");
    }

    #[test]
    fn decides_like_steam() {
        // Never synced: missing locally -> download; only local -> upload.
        assert_eq!(decide(None, Some("a"), None), Plan::Download);
        assert_eq!(decide(Some("a"), None, None), Plan::Upload);
        // Changed only in the cloud / only here.
        assert_eq!(decide(Some("a"), Some("b"), Some("a")), Plan::Download);
        assert_eq!(decide(Some("b"), Some("a"), Some("a")), Plan::Upload);
        // Changed in both, or no record: ask.
        assert_eq!(decide(Some("b"), Some("c"), Some("a")), Plan::Conflict);
        assert_eq!(decide(Some("b"), Some("c"), None), Plan::Conflict);
        assert_eq!(decide(Some("a"), Some("a"), None), Plan::Same);
    }

    #[test]
    fn matches_patterns_and_paths() {
        assert!(glob("*.sav", "slot1.SAV"));
        assert!(glob("save?.dat", "save3.dat"));
        assert!(!glob("*.sav", "slot1.bak"));
        let cfg = CloudConfig {
            quota: 1000,
            max_files: 10,
            save_files: vec![model::SaveRule { root: "GameInstall".into(), path: "saves".into(), pattern: "*.sav".into(), recursive: false }],
            ..Default::default()
        };
        let t = Target { app_id: 10, steam_id: 76561197960265729, install_dir: PathBuf::from("C:/Games/X"), steam_root: Some(PathBuf::from("C:/Steam")), config: Some(cfg), cell_id: 0, prefix_user: None };
        assert_eq!(t.local_path("%GameInstall%saves/a.sav").unwrap(), PathBuf::from("C:/Games/X").join("saves").join("a.sav"));
        assert_eq!(t.local_path("profile.dat").unwrap(), PathBuf::from("C:/Steam/userdata/1/10/remote/profile.dat"));
        assert_eq!(t.expand("{Steam3AccountID}/x"), "1/x");
    }

    #[test]
    fn enforces_save_rules_and_rejects_traversal() {
        let base_target = |config| Target {
            app_id: 10,
            steam_id: 76561197960265729, // account = 1
            install_dir: PathBuf::from("/tmp/sir-cloud-game"),
            steam_root: Some(PathBuf::from("/tmp/sir-cloud-steam")),
            config,
            cell_id: 0,
            prefix_user: None,
        };

        // No config or empty save_files: reject all %Root% prefixes, allow plain remote_dir files.
        let t_none = base_target(None);
        assert!(t_none.local_path("%GameInstall%version.dll").is_none());
        assert!(t_none.local_path("profile.dat").is_some());
        assert!(t_none.local_path("../escape.dat").is_none());
        assert!(t_none.local_path("").is_none());

        let t_empty = base_target(Some(CloudConfig { quota: 1000, max_files: 10, save_files: vec![], ..Default::default() }));
        assert!(t_empty.local_path("%GameInstall%saves/a.sav").is_none());

        // Configured rules: enforce canonical root, rule_dir prefix, recursive flag, and glob pattern.
        let cfg = CloudConfig {
            quota: 1000,
            max_files: 10,
            save_files: vec![
                model::SaveRule { root: "GameInstall".into(), path: "Saves/{Steam3AccountID}".into(), pattern: "*.sav".into(), recursive: false },
                model::SaveRule { root: "GameInstall".into(), path: "Profiles".into(), pattern: "*.cfg".into(), recursive: true },
            ],
            ..Default::default()
        };
        let t_ruled = base_target(Some(cfg));
        assert_eq!(
            t_ruled.local_path("%GameInstall%Saves/1/slot1.sav").unwrap(),
            PathBuf::from("/tmp/sir-cloud-game/Saves/1/slot1.sav")
        );
        assert_eq!(
            t_ruled.local_path("%GameInstall%Saves/{Steam3AccountID}/slot1.sav").unwrap(),
            PathBuf::from("/tmp/sir-cloud-game/Saves/1/slot1.sav")
        );
        assert_eq!(
            t_ruled.local_path("%GameInstall%Profiles/deep/sub/user.cfg").unwrap(),
            PathBuf::from("/tmp/sir-cloud-game/Profiles/deep/sub/user.cfg")
        );
        assert!(t_ruled.local_path("%GameInstall%version.dll").is_none());
        assert!(t_ruled.local_path("%GameInstall%Saves/1/evil.dll").is_none());
        assert!(t_ruled.local_path("%GameInstall%Saves/1/sub/slot1.sav").is_none());
        assert!(t_ruled.local_path("%GameInstall%Saves/2/slot1.sav").is_none());
        assert!(t_ruled.local_path("%GameInstall%Saves/1/../slot1.sav").is_none());
        assert!(t_ruled.local_path("%LinuxHome%.bashrc").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gates_windows_and_mac_roots_unless_proton_prefix_is_set() {
        let mut t = Target {
            app_id: 10,
            steam_id: 76561197960265729,
            install_dir: PathBuf::from("/tmp/sir-cloud-game"),
            steam_root: Some(PathBuf::from("/tmp/sir-cloud-steam")),
            config: None,
            cell_id: 0,
            prefix_user: None,
        };
        assert!(t.root_dir("WinAppDataRoaming").is_none());
        assert!(t.root_dir("WinMyDocuments").is_none());
        assert!(t.root_dir("MacAppSupport").is_none());
        assert!(t.root_dir("LinuxXdgConfigHome").is_some());

        t.prefix_user = Some(PathBuf::from("/tmp/pfx/drive_c/users/steamuser"));
        assert_eq!(
            t.root_dir("WinAppDataRoaming").unwrap(),
            PathBuf::from("/tmp/pfx/drive_c/users/steamuser/AppData/Roaming")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn resolves_linux_root_overrides_for_native_games_only() {
        let cfg = CloudConfig {
            quota: 10_000_000,
            max_files: 100,
            save_files: vec![model::SaveRule {
                root: "WinAppDataLocalLow".into(),
                path: "Team Cherry/Hollow Knight".into(),
                pattern: "*.dat".into(),
                recursive: false,
            }],
            root_overrides: vec![model::RootOverride {
                root: "WinAppDataLocalLow".into(),
                os: "Linux".into(),
                os_compare: "=".into(),
                use_instead: "LinuxXdgConfigHome".into(),
                add_path: String::new(),
                path_transforms: vec![model::PathTransform {
                    find: "Team Cherry/Hollow Knight".into(),
                    replace: "unity3d/Team Cherry/Hollow Knight".into(),
                }],
            }],
        };

        let mut t = Target {
            app_id: 367520,
            steam_id: 76561197960265729,
            install_dir: PathBuf::from("/tmp/hk"),
            steam_root: Some(PathBuf::from("/tmp/steam")),
            config: Some(cfg),
            cell_id: 0,
            prefix_user: None,
        };
        let xdg_cfg = directories::BaseDirs::new().unwrap().config_dir().to_path_buf();
        assert_eq!(
            t.local_path("%WinAppDataLocalLow%Team Cherry/Hollow Knight/user1.dat").unwrap(),
            xdg_cfg.join("unity3d").join("Team Cherry").join("Hollow Knight").join("user1.dat")
        );

        // Proton games must ignore Linux rootoverrides and use the prefix Windows path.
        t.prefix_user = Some(PathBuf::from("/tmp/pfx/drive_c/users/steamuser"));
        assert_eq!(
            t.local_path("%WinAppDataLocalLow%Team Cherry/Hollow Knight/user1.dat").unwrap(),
            PathBuf::from("/tmp/pfx/drive_c/users/steamuser/AppData/LocalLow/Team Cherry/Hollow Knight/user1.dat")
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_intermediate_symlinks_under_save_root() {
        let root = std::env::temp_dir().join(format!("sir-cloud-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let game = root.join("game");
        let outside = root.join("outside");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, game.join("saves")).unwrap();

        let t = Target {
            app_id: 10,
            steam_id: 76561197960265729,
            install_dir: game,
            steam_root: Some(root.join("steam")),
            config: Some(CloudConfig {
                quota: 1000,
                max_files: 10,
                save_files: vec![model::SaveRule { root: "GameInstall".into(), path: "saves".into(), pattern: "*.sav".into(), recursive: false }],
                ..Default::default()
            }),
            cell_id: 0,
            prefix_user: None,
        };
        assert!(t.local_path("%GameInstall%saves/slot1.sav").is_none());
        assert!(prepare_parent_under_root(&t.install_dir, &["saves".into(), "slot1.sav".into()]).is_err());
        let sym_file = outside.join("real.txt");
        std::fs::write(&sym_file, b"secret").unwrap();
        std::os::unix::fs::symlink(&sym_file, t.install_dir.join("link.sav")).unwrap();
        assert!(backup(&t, "link.sav", &t.install_dir.join("link.sav"), 1).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    fn docs_game(root: &Path) -> Target {
        Target {
            app_id: 10,
            steam_id: 76561197960265729,
            install_dir: root.join("lib/steamapps/common/Game"),
            steam_root: Some(root.join("steam")),
            config: Some(CloudConfig {
                quota: 1000,
                max_files: 10,
                save_files: vec![model::SaveRule { root: "WinMyDocuments".into(), path: "Game".into(), pattern: "*.sav".into(), recursive: false }],
                ..Default::default()
            }),
            cell_id: 0,
            prefix_user: local::compat::prefix_user_dir(&root.join("lib/steamapps/common/Game"), 10),
        }
    }

    #[cfg(unix)]
    #[test]
    fn saves_missing_before_play_are_never_uploaded_over() {
        const NAME: &str = "%WinMyDocuments%Game/a.sav";
        let root = tempfile::tempdir().unwrap();
        // The prefix was deleted, but the file still has a place in it, so it
        // is downloaded before the game starts.
        let t = docs_game(root.path());
        let path = t.local_path(NAME).expect("a place inside the prefix Proton will create");
        assert_eq!(path, root.path().join("lib/steamapps/compatdata/10/pfx/drive_c/users/steamuser/Documents/Game/a.sav"));
        let mut snap = Snapshot::default();
        snap.synced(NAME, "cloud".into());
        assert_eq!(decide(None, Some("cloud"), snap.last(NAME, true)), Plan::Download);

        // Couldn't be downloaded, and the game made its own.
        assert!(snap.note_missing(&t));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"new game").unwrap();
        assert_eq!(decide(Some("new"), Some("cloud"), snap.last(NAME, true)), Plan::Conflict);
        // It survives a restart of Aurora, and records without it still load.
        let mut snap: Snapshot = serde_json::from_str(&serde_json::to_string(&snap).unwrap()).unwrap();
        assert_eq!(snap.last(NAME, true), None);
        assert!(serde_json::from_str::<Snapshot>(r#"{"files":{"a":"b"}}"#).unwrap().unseen.is_empty());
        // Deleted from the cloud on purpose stays deleted.
        assert_eq!(decide(Some("new"), None, snap.last(NAME, false)), Plan::Skip);
        // Playing again doesn't clear it; settling the conflict does.
        assert!(!snap.note_missing(&t));
        assert_eq!(snap.last(NAME, true), None);
        snap.synced(NAME, "new".into());
        assert!(!snap.note_missing(&t));
        assert_eq!(decide(Some("newer"), Some("new"), snap.last(NAME, true)), Plan::Upload);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_or_unreadable_save_folder_is_reported() {
        const NAME: &str = "%WinMyDocuments%Game/a.sav";
        let root = tempfile::tempdir().unwrap();
        let t = docs_game(root.path());
        let documents = t.prefix_user.clone().unwrap().join("Documents");
        let elsewhere = root.path().join("disk2");
        std::fs::create_dir_all(&documents).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("a.sav"), b"save").unwrap();
        std::os::unix::fs::symlink(&elsewhere, documents.join("Game")).unwrap();

        let mut blocked = BTreeSet::new();
        assert!(t.scan_local(&mut blocked).is_empty());
        assert_eq!(blocked.into_iter().collect::<Vec<_>>(), [documents.join("Game")]);
        assert!(matches!(t.locate(NAME), Place::Blocked(p) if p == documents.join("Game")));
        assert!(matches!(t.locate("%MacAppSupport%x"), Place::Elsewhere));

        // Links inside the folder: only those that hide something the rule covers.
        std::fs::remove_file(documents.join("Game")).unwrap();
        std::fs::create_dir(documents.join("Game")).unwrap();
        std::fs::write(documents.join("Game/b.sav"), b"save").unwrap();
        for (target, link) in [(elsewhere.clone(), "profile1"), (elsewhere.join("a.sav"), "a.sav"), (elsewhere.join("a.sav"), "a.log")] {
            std::os::unix::fs::symlink(target, documents.join("Game").join(link)).unwrap();
        }
        for recursive in [false, true] {
            let mut t = docs_game(root.path());
            t.config.as_mut().unwrap().save_files[0].recursive = recursive;
            let mut blocked = BTreeSet::new();
            assert_eq!(t.scan_local(&mut blocked).into_keys().collect::<Vec<_>>(), ["%WinMyDocuments%Game/b.sav"]);
            let mut expected = vec![documents.join("Game/a.sav")];
            if recursive {
                expected.push(documents.join("Game/profile1"));
            }
            assert_eq!(blocked.into_iter().collect::<Vec<_>>(), expected);
        }
        std::fs::remove_dir_all(documents.join("Game")).unwrap();

        // A folder that isn't there yet is fine, and not reported.
        let mut blocked = BTreeSet::new();
        assert!(t.scan_local(&mut blocked).is_empty());
        assert!(blocked.is_empty());
        assert!(matches!(t.locate(NAME), Place::File(_)));
    }

    #[cfg(unix)]
    #[test]
    fn files_found_through_a_linked_parent_count_as_present() {
        let root = tempfile::tempdir().unwrap();
        let t = docs_game(root.path());
        let user = t.prefix_user.clone().unwrap();
        let disk2 = root.path().join("disk2");
        std::fs::create_dir_all(disk2.join("Game")).unwrap();
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(disk2.join("Game/a.sav"), b"save").unwrap();
        std::os::unix::fs::symlink(&disk2, user.join("Documents")).unwrap();
        let mut snap = Snapshot::default();
        snap.synced("%WinMyDocuments%Game/a.sav", "x".into());
        assert!(!snap.note_missing(&t), "the scan finds it, so uploads keep working");
    }
}
