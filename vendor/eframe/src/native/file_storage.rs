use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::LoadProblem;

/// The folder where `eframe` will store its state.
///
/// The given `app_id` is either the
/// [`egui::ViewportBuilder::app_id`] of [`crate::NativeOptions::viewport`]
/// or the title argument to [`crate::run_native`].
///
/// On native, the path is:
/// * Linux:   `/home/UserName/.local/share/APP_ID`
/// * macOS:   `/Users/UserName/Library/Application Support/APP_ID`
/// * Windows: `C:\Users\UserName\AppData\Roaming\APP_ID\data`
pub fn storage_dir(app_id: &str) -> Option<PathBuf> {
    use egui::os::OperatingSystem as OS;
    use std::env::var_os;
    match OS::from_target_os() {
        OS::Nix => var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::home_dir().map(|p| p.join(".local").join("share")))
            .map(|p| {
                p.join(
                    app_id
                        .to_lowercase()
                        .replace(|c: char| c.is_ascii_whitespace(), ""),
                )
            }),
        OS::Mac => std::env::home_dir().map(|p| {
            p.join("Library")
                .join("Application Support")
                .join(app_id.replace(|c: char| c.is_ascii_whitespace(), "-"))
        }),
        OS::Windows => roaming_appdata().map(|p| p.join(app_id).join("data")),
        OS::Unknown | OS::Android | OS::IOS => None,
    }
}

// Adapted from
// https://github.com/rust-lang/cargo/blob/6e11c77384989726bb4f412a0e23b59c27222c34/crates/home/src/windows.rs#L19-L37
#[cfg(all(windows, not(target_vendor = "uwp")))]
#[expect(unsafe_code)]
fn roaming_appdata() -> Option<PathBuf> {
    use core::ptr;
    use core::slice;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;

    use windows_sys::Win32::Foundation::S_OK;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        FOLDERID_RoamingAppData, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath,
    };

    unsafe extern "C" {
        fn wcslen(buf: *const u16) -> usize;
    }
    let mut path_raw = ptr::null_mut();

    // SAFETY: SHGetKnownFolderPath allocates for us, we don't pass any pointers to it.
    // See https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shgetknownfolderpath
    let result = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_RoamingAppData,
            KF_FLAG_DONT_VERIFY as u32,
            core::ptr::null_mut(),
            &raw mut path_raw,
        )
    };

    let path = if result == S_OK {
        // SAFETY: SHGetKnownFolderPath indicated success and is supposed to allocate a null-terminated string for us.
        let path_slice = unsafe { slice::from_raw_parts(path_raw, wcslen(path_raw)) };
        Some(PathBuf::from(OsString::from_wide(path_slice)))
    } else {
        None
    };

    // SAFETY:
    // This memory got allocated by SHGetKnownFolderPath, we didn't touch anything in the process.
    // A null ptr is a no-op for `CoTaskMemFree`, so in case this failed we're still good.
    // https://learn.microsoft.com/en-us/windows/win32/api/combaseapi/nf-combaseapi-cotaskmemfree
    unsafe { CoTaskMemFree(path_raw.cast()) };

    path
}

#[cfg(any(not(windows), target_vendor = "uwp"))]
fn roaming_appdata() -> Option<PathBuf> {
    None
}

// ----------------------------------------------------------------------------

/// A key-value store backed by a [RON](https://github.com/ron-rs/ron) file on disk.
/// Used to restore egui state, glow window position/size and app state.
pub struct FileStorage {
    ron_filepath: PathBuf,
    kv: HashMap<String, String>,
    dirty: bool,
    /// The last write failed: try again on the next flush.
    failed: Arc<AtomicBool>,
    problem: Option<LoadProblem>,
    /// The copy made by [`crate::Storage::backup`].
    backup: RefCell<Option<PathBuf>>,
    /// The file has something in it we couldn't read and there is no copy of
    /// it yet, so it must not be written.
    needs_backup: Cell<bool>,
    last_save_join_handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for FileStorage {
    fn drop(&mut self) {
        if let Some(join_handle) = self.last_save_join_handle.take() {
            profiling::scope!("wait_for_save");
            join_handle.join().ok();
        }
    }
}

impl FileStorage {
    /// Store the state in this .ron file.
    pub fn from_ron_filepath(ron_filepath: impl Into<PathBuf>) -> Self {
        profiling::function_scope!();
        let ron_filepath: PathBuf = ron_filepath.into();
        log::debug!("Loading app state from {}…", ron_filepath.display());
        let (kv, problem) = match read_state(&ron_filepath) {
            Ok(kv) => (kv, None),
            Err(problem) => (HashMap::default(), Some(problem)),
        };
        let storage = Self {
            kv,
            ron_filepath,
            dirty: false,
            failed: Default::default(),
            backup: Default::default(),
            needs_backup: Cell::new(false),
            last_save_join_handle: None,
            problem,
        };
        if matches!(storage.problem, Some(LoadProblem::Damaged(_))) {
            crate::Storage::backup(&storage);
        }
        storage
    }

    /// Find a good place to put the files that the OS likes.
    pub fn from_app_id(app_id: &str) -> Option<Self> {
        profiling::function_scope!();
        if let Some(data_dir) = storage_dir(app_id) {
            if let Err(err) = std::fs::create_dir_all(&data_dir) {
                log::warn!(
                    "Saving disabled: Failed to create app path at {}: {err}",
                    data_dir.display()
                );
                None
            } else {
                Some(Self::from_ron_filepath(data_dir.join("app.ron")))
            }
        } else {
            log::warn!("Saving disabled: Failed to find path to data_dir.");
            None
        }
    }
}

impl crate::Storage for FileStorage {
    fn get_string(&self, key: &str) -> Option<String> {
        self.kv.get(key).cloned()
    }

    fn set_string(&mut self, key: &str, value: String) {
        if self.kv.get(key) != Some(&value) {
            self.kv.insert(key.to_owned(), value);
            self.dirty = true;
        }
    }

    fn remove_string(&mut self, key: &str) {
        self.kv.remove(key);
        self.dirty = true;
    }

    fn load_problem(&self) -> Option<&LoadProblem> {
        self.problem.as_ref()
    }

    fn backup(&self) -> Option<PathBuf> {
        let mut backup = self.backup.borrow_mut();
        if backup.is_none() {
            match back_up(&self.ron_filepath) {
                Ok(path) => *backup = Some(path),
                Err(err) => log::warn!("Failed to back up {}: {err}", self.ron_filepath.display()),
            }
        }
        self.needs_backup.set(backup.is_none());
        backup.clone()
    }

    fn flush(&mut self) {
        // Couldn't be read: it may well be fine, so don't replace it.
        if matches!(self.problem, Some(LoadProblem::Unreadable(_))) {
            return;
        }
        if self.dirty || self.failed.load(Ordering::Relaxed) {
            if self.needs_backup.get() && crate::Storage::backup(self).is_none() {
                return;
            }
            profiling::scope!("FileStorage::flush");
            self.dirty = false;

            let file_path = self.ron_filepath.clone();
            let kv = self.kv.clone();
            let failed = self.failed.clone();

            if let Some(join_handle) = self.last_save_join_handle.take() {
                // wait for previous save to complete.
                join_handle.join().ok();
            }

            let result = std::thread::Builder::new()
                .name("eframe_persist".to_owned())
                .spawn(move || {
                    let result = save_to_disk(&file_path, &kv);
                    if let Err(err) = &result {
                        log::warn!("Failed to save app state to {}: {err}", file_path.display());
                    }
                    failed.store(result.is_err(), Ordering::Relaxed);
                });
            match result {
                Ok(join_handle) => {
                    self.last_save_join_handle = Some(join_handle);
                }
                Err(err) => {
                    self.dirty = true;
                    log::warn!("Failed to spawn thread to save app state: {err}");
                }
            }
        }
    }
}

/// Write the state to a new file next to the old one, then put it in its
/// place: a crash, a full disk or a power cut leaves the old state or the new
/// one, never half of it.
fn save_to_disk(file_path: &Path, kv: &HashMap<String, String>) -> std::io::Result<()> {
    profiling::function_scope!();

    // A link (say, to a synced folder) stays one: replace what it points to.
    let target = std::fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_owned());
    let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    std::fs::create_dir_all(dir)?;

    let old = std::fs::metadata(&target).ok();
    if old.as_ref().is_some_and(|m| m.permissions().readonly()) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }

    let mut text = Vec::new();
    ron::Options::default()
        .to_io_writer_pretty(&mut text, kv, Default::default())
        .map_err(std::io::Error::other)?;

    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(name);
    temp_name.push(format!(".{}.tmp", std::process::id()));
    let temp = dir.join(temp_name);
    // One left by a crash.
    std::fs::remove_file(&temp).ok();

    let result = write_new(&temp, &text, old.as_ref()).and_then(|()| replace(&temp, &target));
    if result.is_err() {
        std::fs::remove_file(&temp).ok();
    } else {
        sync_dir(dir);
        log::trace!("Persisted to {}", target.display());
    }
    result
}

/// Write `data` to a file that doesn't exist yet, and wait until it's on the
/// disk. `like`: the file whose permissions it gets.
fn write_new(path: &Path, data: &[u8], like: Option<&std::fs::Metadata>) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if like.is_some() {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    if let Some(like) = like {
        file.set_permissions(like.permissions())?;
    }
    #[cfg(not(unix))]
    let _ = like;
    file.write_all(data)?;
    file.sync_all()
}

/// Rename over `to`. On Windows another program (antivirus, backup) can have
/// the file open for a moment, so try for a while there.
fn replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = if cfg!(windows) { 10 } else { 1 };
    loop {
        tries -= 1;
        match std::fs::rename(from, to) {
            Err(_) if tries > 0 => std::thread::sleep(Duration::from_millis(50)),
            result => return result,
        }
    }
}

/// Make the rename itself last (Windows has no such thing, nor needs it).
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(dir) {
        dir.sync_all().ok();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Copy the file to `<name>.bak-<unix time>` next to it, unless an earlier
/// copy has the same contents.
fn back_up(path: &Path) -> std::io::Result<PathBuf> {
    let path = std::fs::canonicalize(path)?;
    let data = std::fs::read(&path)?;
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    let prefix = format!("{}.bak-", name.to_string_lossy());
    for entry in std::fs::read_dir(dir)?.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix)
            && entry.metadata().is_ok_and(|m| m.is_file() && m.len() == data.len() as u64)
            && std::fs::read(entry.path()).is_ok_and(|old| old == data)
        {
            return Ok(entry.path());
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let metadata = std::fs::metadata(&path).ok();
    for n in now.. {
        let copy = dir.join(format!("{prefix}{n}"));
        match write_new(&copy, &data, metadata.as_ref()) {
            Ok(()) => {
                log::warn!("Kept a copy of the saved app state at {}", copy.display());
                return Ok(copy);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                std::fs::remove_file(&copy).ok();
                return Err(err);
            }
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

// ----------------------------------------------------------------------------

fn read_state(path: &Path) -> Result<HashMap<String, String>, LoadProblem> {
    profiling::function_scope!();
    let mut tries = 10;
    let data = loop {
        tries -= 1;
        match std::fs::read(path) {
            Ok(data) => break data,
            // First run.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::default()),
            // Another program can have it open for a moment.
            Err(_) if tries > 0 => std::thread::sleep(Duration::from_millis(50)),
            Err(err) => {
                log::error!("Saving disabled: failed to read {}: {err}", path.display());
                return Err(LoadProblem::Unreadable(err.to_string()));
            }
        }
    };
    let text = String::from_utf8(data)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
    ron::from_str(&text).map_err(|err| {
        log::warn!("Failed to parse RON: {err}");
        LoadProblem::Damaged(text)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directories_storage_dir(app_id: &str) -> Option<PathBuf> {
        directories::ProjectDirs::from("", "", app_id)
            .map(|proj_dirs| proj_dirs.data_dir().to_path_buf())
    }

    #[test]
    fn storage_path_matches_directories() {
        use super::storage_dir;
        for app_id in [
            "MyApp", "My App", "my_app", "my-app", "My.App", "my/app", "my:app", r"my\app",
        ] {
            assert_eq!(directories_storage_dir(app_id), storage_dir(app_id));
        }
    }
}
