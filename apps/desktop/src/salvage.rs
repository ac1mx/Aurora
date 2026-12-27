//! Getting back what still reads from damaged saved data: a file cut short,
//! or a value this version doesn't know (after a downgrade). One bad value
//! must not take every other setting with it.
//!
//! Works on RON and JSON alike: both are nested `(…)`, `{…}` and `[…]` lists
//! of `key: value`. Every part is read on its own, and those that fail are
//! left out, as deep down as possible.

use serde::de::DeserializeOwned;
use std::sync::atomic::{AtomicBool, Ordering};

/// Something was left out since [`take_lost`] was last asked.
static LOST: AtomicBool = AtomicBool::new(false);

/// Was anything left out of what was read since the last call?
pub fn take_lost() -> bool {
    LOST.swap(false, Ordering::Relaxed)
}

/// An extension's saved data, with the parts that don't read back at their
/// defaults.
pub fn json<T: DeserializeOwned + Default>(data: &str) -> T {
    json_checked(data).0
}

/// Like [`json`], also saying whether anything was left out.
pub fn json_checked<T: DeserializeOwned + Default>(data: &str) -> (T, bool) {
    if data.is_empty() {
        return (T::default(), false);
    }
    let error = match serde_json::from_str(data) {
        Ok(v) => return (v, false),
        Err(e) => e,
    };
    tracing::warn!("saved data is damaged, keeping what still reads: {error}");
    LOST.store(true, Ordering::Relaxed);
    let kept = salvage(&close(data), &|s| serde_json::from_str::<T>(s).is_ok());
    (kept.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(), true)
}

/// The app's saved settings, see [`json`].
pub fn ron<T: DeserializeOwned + Default>(data: &str) -> T {
    let error = match ron::from_str(data) {
        Ok(v) => return v,
        Err(e) => e,
    };
    tracing::warn!("settings are damaged, keeping what still reads: {error}");
    LOST.store(true, Ordering::Relaxed);
    let kept = salvage(&close(data), &|s| ron::from_str::<T>(s).is_ok());
    kept.and_then(|s| ron::from_str(&s).ok()).unwrap_or_default()
}

/// `text` without the parts that keep it from passing `reads`, or `None` when
/// nothing of it can stay.
fn salvage(text: &str, reads: &dyn Fn(&str) -> bool) -> Option<String> {
    if reads(text) {
        return Some(text.to_string());
    }
    let (open, parts, end) = split(text)?;
    let wrap = |inner: &str| format!("{open}{inner}{end}");
    let kept: Vec<String> = parts
        .into_iter()
        .filter_map(|part| {
            let (key, value) = part.split_at(value_start(part));
            salvage(value, &|v| reads(&wrap(&format!("{key}{v}")))).map(|v| format!("{key}{v}"))
        })
        .collect();
    let out = wrap(&kept.join(","));
    reads(&out).then_some(out)
}

/// Calls `f(position, character, depth)` for everything outside strings, with
/// the depth around it, until it returns false. Returns where an unfinished
/// string starts.
fn walk(text: &str, mut f: impl FnMut(usize, char, usize) -> bool) -> Option<usize> {
    let (mut depth, mut string, mut escaped) = (0usize, None, false);
    for (i, c) in text.char_indices() {
        if string.is_some() {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => {
                    string = None;
                    if !f(i, c, depth) {
                        return None;
                    }
                }
                _ => {}
            }
            continue;
        }
        match c {
            '"' => string = Some(i),
            '(' | '[' | '{' => {
                if !f(i, c, depth) {
                    return None;
                }
                depth += 1;
            }
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                if !f(i, c, depth) {
                    return None;
                }
            }
            _ if !f(i, c, depth) => return None,
            _ => {}
        }
    }
    string
}

/// The start of a list (`{`, or `Some(`), its parts, and its closing bracket.
fn split(text: &str) -> Option<(&str, Vec<&str>, &str)> {
    let text = text.trim();
    let start = text.find(['(', '[', '{'])? + 1;
    // Not a string that has a bracket in it.
    if !text[..start - 1].chars().all(|c| c.is_alphanumeric() || c == '_') || !text.ends_with([')', ']', '}']) || text.len() <= start {
        return None;
    }
    let (mut parts, mut from) = (Vec::new(), start);
    walk(text, |i, c, depth| {
        if c == ',' && depth == 1 {
            parts.push(&text[from..i]);
            from = i + 1;
        }
        true
    });
    let end = text.len() - 1;
    parts.push(&text[from.min(end)..end]);
    parts.retain(|p| !p.trim().is_empty());
    Some((&text[..start], parts, &text[end..]))
}

/// Where the value starts in `key: value` (0 when there is no key).
fn value_start(part: &str) -> usize {
    let mut at = 0;
    walk(part, |i, c, depth| {
        if c == ':' && depth == 0 {
            at = i + 1;
        }
        at == 0
    });
    at
}

/// Close what a cut-off text left open. A value cut short goes, as it could
/// read as another one, except saved data inside a string: that is cut back
/// the same way when it's read itself.
fn close(text: &str) -> String {
    // A crash can leave the unwritten end of a file as zeros.
    let text = text.trim_end_matches('\0');
    let (mut open, mut good) = (Vec::new(), 0);
    let string = walk(text, |i, c, _| {
        match c {
            '(' => open.push(')'),
            '[' => open.push(']'),
            '{' => open.push('}'),
            ')' | ']' | '}' => {
                if open.last() != Some(&c) {
                    return false;
                }
                open.pop();
            }
            ',' => {
                good = i;
                return true;
            }
            '"' => {}
            _ => return true,
        }
        good = i + 1;
        !open.is_empty()
    });
    let mut out = match string {
        Some(from) if text[from + 1..].starts_with(['(', '[', '{']) => {
            let mut kept = &text[from..];
            // Not in the middle of an escape (`\u{1f600}` is the longest).
            let mut escape = None;
            let mut chars = kept.char_indices();
            while let Some((i, c)) = chars.next() {
                if c == '\\' {
                    escape = Some((i, chars.next().map(|(_, c)| c)));
                }
            }
            if let Some((i, next)) = escape
                && (next.is_none() || (matches!(next, Some('u' | 'x')) && kept.len() - i < 10))
            {
                kept = &kept[..i];
            }
            format!("{}{kept}\"", &text[..from])
        }
        _ => text[..good].to_string(),
    };
    out.extend(open.iter().rev());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    #[serde(default)]
    struct Inner {
        mode: Mode,
        note: String,
        list: Vec<u32>,
    }

    #[derive(Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    enum Mode {
        #[default]
        A,
        B,
    }

    #[derive(Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
    #[serde(default)]
    struct Outer {
        name: Option<String>,
        games: BTreeMap<u32, Inner>,
        zoom: f32,
        mode: Option<Mode>,
        data: BTreeMap<String, String>,
    }

    fn sample() -> Outer {
        let inner = |note: &str| Inner { mode: Mode::B, note: note.into(), list: vec![1, 2, 3] };
        Outer {
            name: Some("a \"b\" (c, {d".into()),
            games: [(5, inner("x: y, z")), (6, inner("\\"))].into(),
            zoom: 1.25,
            mode: Some(Mode::B),
            data: [("k".to_string(), serde_json::to_string(&BTreeMap::from([("p", "q"), ("r", "s")])).unwrap())].into(),
        }
    }

    #[test]
    fn one_unknown_value_costs_only_itself() {
        let text = ron::to_string(&sample()).unwrap();
        let mut want = sample();
        want.games.get_mut(&5).unwrap().mode = Mode::A;
        assert_eq!(super::ron::<Outer>(&text.replacen("mode:B", "mode:Later(3)", 1)), want);
        assert!(LOST.load(Ordering::Relaxed));

        let text = serde_json::to_string(&sample()).unwrap();
        let (got, lost) = json_checked::<Outer>(&text.replacen("\"mode\":\"B\"", "\"mode\":{\"Later\":[1]}", 1));
        assert!(lost);
        assert_eq!(got, want);
        let mut want = sample();
        want.mode = None;
        assert_eq!(super::ron::<Outer>(&ron::to_string(&sample()).unwrap().replace("mode:Some(B)", "mode:Some(Later)")), want);
        assert_eq!(json_checked::<Outer>(&text), (sample(), false));
    }

    /// Cut anywhere, what comes back is only ever what was saved.
    #[test]
    fn a_text_cut_anywhere_keeps_what_was_whole() {
        let whole = sample();
        for text in [ron::to_string(&whole).unwrap(), serde_json::to_string(&whole).unwrap()] {
            let mut most = 0;
            for at in (0..text.len()).filter(|at| text.is_char_boundary(*at)) {
                let cut = &text[..at];
                let got: Outer = if text.starts_with('(') { super::ron(cut) } else { json(cut) };
                assert!(got.name.is_none() || got.name == whole.name, "{cut}");
                assert!(got.zoom == 0.0 || got.zoom == whole.zoom, "{cut}");
                for (id, g) in &got.games {
                    let w = &whole.games[id];
                    assert!((g.note.is_empty() || g.note == w.note) && w.list.starts_with(&g.list), "{cut}");
                }
                if let Some(d) = got.data.get("k") {
                    let data: BTreeMap<String, String> = json(d);
                    assert!(data.iter().all(|(k, v)| (k == "p" && v == "q") || (k == "r" && v == "s")), "{cut}");
                }
                assert!(got.games.len() >= most, "{cut}");
                most = got.games.len();
            }
            assert_eq!(most, 2);
        }
    }

    #[test]
    fn unreadable_text_gives_the_defaults() {
        for text in ["\0\0\0", "garbage", ")", "\"", "(((((", "(name:", "{\"games\""] {
            assert_eq!(super::ron::<Outer>(text), Outer::default(), "{text}");
            assert_eq!(json::<Outer>(text), Outer::default(), "{text}");
        }
        assert_eq!(json_checked::<Outer>(""), (Outer::default(), false));
    }
}

/// The settings file itself (vendor/eframe, which has no test run of its own).
#[cfg(test)]
mod file_tests {
    use eframe::{FileStorage, Storage as _};
    use std::path::{Path, PathBuf};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eframe-storage-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn read(path: &Path) -> String {
        FileStorage::from_ron_filepath(path).get_string("k").unwrap()
    }

    fn save(path: &Path, value: &str) {
        let mut storage = FileStorage::from_ron_filepath(path);
        storage.set_string("k", value.to_owned());
        storage.flush();
    }

    #[test]
    fn a_save_replaces_the_file_whole() {
        let dir = temp_dir("whole");
        let path = dir.join("app.ron");
        save(&path, "one");
        // Someone reading the old file while it's replaced still has all of it.
        let mut old = std::fs::File::open(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        save(&path, "two");
        let mut text = String::new();
        std::io::Read::read_to_string(&mut old, &mut text).unwrap();
        assert!(text.contains("one"), "{text:?}");
        assert_eq!(read(&path), "two");
        assert_eq!(files(&dir), ["app.ron"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
            // Through a link, the file it points to is the one replaced.
            let link = dir.join("link.ron");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            save(&link, "three");
            assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
            assert_eq!(read(&path), "three");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_damaged_file_is_copied_before_it_is_replaced() {
        let dir = temp_dir("damaged");
        let path = dir.join("app.ron");
        std::fs::write(&path, "{\"k\": \"cut sho").unwrap();
        let mut storage = FileStorage::from_ron_filepath(&path);
        assert!(matches!(storage.load_problem(), Some(eframe::LoadProblem::Damaged(text)) if text == "{\"k\": \"cut sho"));
        // Opened again before anything was saved: no second copy.
        FileStorage::from_ron_filepath(&path);
        storage.set_string("k", "new".into());
        storage.flush();
        let copy = storage.backup().unwrap();
        drop(storage);
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "{\"k\": \"cut sho");
        assert_eq!(read(&path), "new");
        assert_eq!(files(&dir).len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        let dir = temp_dir("unreadable");
        // A folder can't be read as a file, whoever runs the test.
        let path = dir.join("app.ron");
        std::fs::create_dir(&path).unwrap();
        let mut storage = FileStorage::from_ron_filepath(&path);
        assert!(matches!(storage.load_problem(), Some(eframe::LoadProblem::Unreadable(_))));
        storage.set_string("k", "new".into());
        storage.flush();
        drop(storage);
        assert!(path.is_dir());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_failed_save_is_tried_again() {
        let dir = temp_dir("retry");
        let sub = dir.join("sub");
        let mut storage = FileStorage::from_ron_filepath(sub.join("app.ron"));
        // The folder's place is taken by a file, so nothing can be written.
        std::fs::write(&sub, "").unwrap();
        storage.set_string("k", "v".into());
        storage.flush();
        std::thread::sleep(std::time::Duration::from_millis(300));
        std::fs::remove_file(&sub).unwrap();
        storage.flush();
        drop(storage);
        assert_eq!(read(&sub.join("app.ron")), "v");
        std::fs::remove_dir_all(&dir).ok();
    }
}
