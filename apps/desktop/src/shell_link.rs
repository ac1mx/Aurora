//! Windows `.lnk` shortcuts through the shell's own `IShellLinkW`.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::MAX_PATH;
use windows::Win32::Storage::FileSystem::WIN32_FIND_DATAW;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, STGM_READ};
use windows::Win32::UI::Shell::{IShellLinkW, SHCNE_CREATE, SHCNE_DELETE, SHCNE_UPDATEDIR, SHCNF_PATHW, SHChangeNotify, ShellLink, SLGP_RAWPATH};
use windows::core::{Interface, PCWSTR};

/// A shortcut's target and arguments.
pub struct Link {
    pub target: PathBuf,
    pub arguments: String,
}

/// What a new shortcut runs and how it looks.
pub struct NewLink<'a> {
    pub target: &'a Path,
    pub arguments: &'a str,
    pub description: &'a str,
    /// Where the icon comes from (an exe, icon 0).
    pub icon: &'a Path,
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Balances the `CoInitializeEx` of the thread that asks (the UI thread
/// already has COM; asking again only bumps its count).
struct Com(bool);

impl Com {
    fn enter() -> Self {
        // SAFETY: plain COM initialization; undone in `drop` when it succeeded.
        Com(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: pairs the successful `CoInitializeEx` in `enter`.
            unsafe { CoUninitialize() };
        }
    }
}

fn new_link() -> Result<IShellLinkW, String> {
    // SAFETY: creates the in-process shell link object.
    unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }.map_err(|e| format!("Windows couldn't make a shortcut: {e}"))
}

/// Write `link` (a `.lnk` path), replacing any shortcut already there.
pub fn create(link: &Path, new: &NewLink) -> Result<(), String> {
    let _com = Com::enter();
    let shell_link = new_link()?;
    let target = wide(new.target.as_os_str());
    let arguments = wide(OsStr::new(new.arguments));
    let description = wide(OsStr::new(new.description));
    let icon = wide(new.icon.as_os_str());
    let work_dir = wide(new.target.parent().unwrap_or(new.target).as_os_str());
    let out = wide(link.as_os_str());
    let step = |what: &str, e: windows::core::Error| format!("{what}: {e}");
    // SAFETY: every buffer is NUL-terminated and outlives the calls below.
    unsafe {
        shell_link.SetPath(PCWSTR(target.as_ptr())).map_err(|e| step("target", e))?;
        shell_link.SetArguments(PCWSTR(arguments.as_ptr())).map_err(|e| step("arguments", e))?;
        shell_link.SetWorkingDirectory(PCWSTR(work_dir.as_ptr())).map_err(|e| step("folder", e))?;
        shell_link.SetDescription(PCWSTR(description.as_ptr())).map_err(|e| step("description", e))?;
        shell_link.SetIconLocation(PCWSTR(icon.as_ptr()), 0).map_err(|e| step("icon", e))?;
        let file: IPersistFile = shell_link.cast().map_err(|e| step("file", e))?;
        file.Save(PCWSTR(out.as_ptr()), true).map_err(|e| step("save", e))?;
    }
    notify(SHCNE_CREATE, link);
    Ok(())
}

/// Read a `.lnk`'s target and arguments, if it is one Windows can open.
pub fn read(link: &Path) -> Option<Link> {
    let _com = Com::enter();
    let shell_link = new_link().ok()?;
    let path = wide(link.as_os_str());
    let mut target = [0u16; MAX_PATH as usize];
    let mut arguments = [0u16; 2048];
    let mut find = WIN32_FIND_DATAW::default();
    // SAFETY: the buffers and `find` live across the calls; `path` is NUL-terminated.
    unsafe {
        let file: IPersistFile = shell_link.cast().ok()?;
        file.Load(PCWSTR(path.as_ptr()), STGM_READ).ok()?;
        shell_link.GetPath(&mut target, &mut find, SLGP_RAWPATH.0 as u32).ok()?;
        shell_link.GetArguments(&mut arguments).ok()?;
    }
    let text = |buf: &[u16]| String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())]);
    Some(Link { target: PathBuf::from(text(&target)), arguments: text(&arguments) })
}

/// Tell Explorer a shortcut appeared or went, so an open desktop shows it
/// without a manual refresh.
pub fn notify(event: windows::Win32::UI::Shell::SHCNE_ID, path: &Path) {
    let item = wide(path.as_os_str());
    // SAFETY: `item` is a NUL-terminated path that lives across the calls.
    unsafe {
        SHChangeNotify(event, SHCNF_PATHW, Some(item.as_ptr().cast()), None);
        if let Some(dir) = path.parent() {
            let dir = wide(dir.as_os_str());
            SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_PATHW, Some(dir.as_ptr().cast()), None);
        }
    }
}

/// Delete a shortcut file and let Explorer know.
pub fn remove(path: &Path) -> bool {
    let removed = std::fs::remove_file(path).is_ok();
    if removed {
        notify(SHCNE_DELETE, path);
    }
    removed
}
