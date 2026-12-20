//! The in-game overlay, drawn inside the game like Steam's.
//!
//! The app's old overlay was a separate always-on-top window. Exclusive
//! fullscreen games minimize when another window takes focus, so Shift+Tab
//! hid the game. Steam draws its overlay inside the game instead, and so do
//! we, for games Aurora starts with this DLL:
//!
//! - `d3d11`: hooks DXGI `Present`/`Present1`/`ResizeBuffers`/`ResizeBuffers1`
//!   for D3D11 games and hands non-D3D11 DXGI swap chains off to `d3d12`.
//! - `d3d12`: captures `ID3D12CommandQueue::ExecuteCommandLists` and renders
//!   directly via a self-contained D3D12 command list (Windows + VKD3D-Proton).
//! - `d3d9`: hooks `IDirect3DDevice9::Present`/`Reset` and `D3D9Ex`
//!   `PresentEx`/`ResetEx` with `IDirect3DStateBlock9` save/restore.
//! - `opengl`: IAT-hooks `wglSwapBuffers` / `SwapBuffers` and draws in a
//!   saved/restored GL state (Core & Compatibility profiles).
//! - `vulkan`: IAT-hooks `vulkan-1.dll` (`vkGetInstanceProcAddr`,
//!   `vkGetDeviceProcAddr`, `vkQueuePresentKHR`, ...) and renders with
//!   embedded SPIR-V shaders.
//! - `input`: Shift+Tab, and while the overlay is open, the game's mouse and
//!   keyboard go to the overlay, the cursor shows and the game can't lock it.
//! - this file: the pipe to the app. The app runs the overlay's UI (the same
//!   egui code as before) and sends triangles and textures to draw. If no
//!   renderer hook observes a frame, the app keeps its window overlay fallback.
//!
//! Wire format: `wire.rs`, shared with the app.

pub mod util;
pub mod vulkan;
pub mod wire;

#[cfg(windows)]
mod d3d11;
#[cfg(windows)]
mod d3d12;
#[cfg(windows)]
mod d3d9;
#[cfg(windows)]
pub(crate) mod hook;
#[cfg(windows)]
mod input;
#[cfg(windows)]
mod opengl;
#[cfg(windows)]
mod pad;
#[cfg(windows)]
pub(crate) use input::patch_module;

/// True while the in-game overlay is open and capturing input.
pub(crate) fn is_open() -> bool {
    #[cfg(windows)]
    {
        shared::is_open()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use wire::{Mesh, TexSet};

/// F12 (or configured hotkey) asked for a screenshot; the next frame drawn captures it.
pub static SHOT: AtomicBool = AtomicBool::new(false);

static OVERLAY_MODS: AtomicU8 = AtomicU8::new(wire::MOD_SHIFT);
static OVERLAY_VK: AtomicU32 = AtomicU32::new(0x09); // VK_TAB
static SHOT_MODS: AtomicU8 = AtomicU8::new(0);
static SHOT_VK: AtomicU32 = AtomicU32::new(0x7B); // VK_F12
#[cfg(windows)]
static HOTKEYS_INIT: std::sync::Once = std::sync::Once::new();

#[cfg(windows)]
fn init_hotkeys() {
    HOTKEYS_INIT.call_once(|| {
        let ov = util::parse_hotkey_env(std::env::var("AURORA_OVERLAY_HOTKEY").ok().as_deref(), (wire::MOD_SHIFT, 0x09));
        let sh = util::parse_hotkey_env(std::env::var("AURORA_SCREENSHOT_KEY").ok().as_deref(), (0, 0x7B));
        set_hotkeys(ov.0, ov.1, sh.0, sh.1);
    });
}

pub fn set_hotkeys(overlay_mods: u8, overlay_vk: u32, shot_mods: u8, shot_vk: u32) {
    if overlay_vk != 0 {
        OVERLAY_MODS.store(overlay_mods & 0x07, Ordering::Relaxed);
        OVERLAY_VK.store(overlay_vk, Ordering::Relaxed);
    }
    if shot_vk != 0 {
        SHOT_MODS.store(shot_mods & 0x07, Ordering::Relaxed);
        SHOT_VK.store(shot_vk, Ordering::Relaxed);
    }
}

#[cfg(windows)]
pub fn overlay_hotkey() -> (u8, u32) {
    init_hotkeys();
    (OVERLAY_MODS.load(Ordering::Relaxed), OVERLAY_VK.load(Ordering::Relaxed))
}

#[cfg(windows)]
pub fn screenshot_hotkey() -> (u8, u32) {
    init_hotkeys();
    (SHOT_MODS.load(Ordering::Relaxed), SHOT_VK.load(Ordering::Relaxed))
}

/// The screenshot hotkey was pressed: hooked games get `ScreenshotRequested`,
/// otherwise the active renderer captures the next frame.
pub fn screenshot_key() {
    if !crate::screenshots::game_takes_them() {
        SHOT.store(true, Ordering::Relaxed);
    }
    crate::screenshots::requested_by_key();
}

/// Tell the app something (dropped if not connected).
pub fn tell_app(m: wire::FromGame) {
    #[cfg(windows)]
    shared::tell(m);
    #[cfg(not(windows))]
    let _ = m;
}

#[cfg(windows)]
fn is_vk_layer_env() -> bool {
    std::env::var("AURORA_VK_OVERLAY").ok().as_deref() == Some("1")
        && std::env::var("DISABLE_AURORA_OVERLAY").ok().as_deref() != Some("1")
}

/// True on Proton when Linux `libVkLayer_aurora_overlay.so` owns rendering/input
/// underneath `winevulkan.dll` (DXVK, vkd3d-proton, WineD3D-Vulkan).
#[cfg(windows)]
pub fn vk_layer_handles_this() -> bool {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::core::w;
    is_vk_layer_env() && unsafe { GetModuleHandleW(w!("winevulkan.dll")).is_ok() }
}

/// What the app last asked to draw.
pub struct Frame {
    pub pixels_per_point: f32,
    pub meshes: Vec<Mesh>,
}

pub enum TexOp {
    Set(TexSet),
    Free(u64),
}

/// Start the overlay for a game Aurora started (once per process).
pub fn start() {
    #[cfg(windows)]
    {
        use std::sync::Once;
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            if std::env::var_os("STEAMINRUST_NO_INGAME_OVERLAY").is_some()
                || std::env::var("AURORA_DISABLE_OVERLAY").ok().as_deref() == Some("1")
            {
                crate::log!("overlay: disabled for this launch");
                return;
            }
            init_hotkeys();
            let Some((pipe, token)) = crate::ipc::target() else { return };
            // Proton games reach the Linux app over loopback; an older app
            // without an overlay port can't draw it.
            if pipe.starts_with("tcp:") && !pipe.contains('/') {
                crate::log!("overlay: the app has no overlay socket");
                return;
            }
            let _ = std::thread::Builder::new().name("sir-overlay".into()).spawn(move || {
                // Install DXGI (D3D11 + D3D12) up front, and probe any already-loaded
                // D3D9 / D3D12 / OpenGL / Vulkan modules; `shared::run` keeps polling
                // for late-loaded graphics DLLs until one renderer hooks a frame.
                let _ = d3d11::install();
                install_pending_hooks();
                shared::run(wire::pipe_name(&pipe), token);
            });
        });
    }
}

/// Probe graphics DLLs that the game may load after `SteamAPI_Init()`.
#[cfg(windows)]
fn install_pending_hooks() {
    let _ = d3d12::install_if_loaded();
    let _ = d3d9::install_if_loaded();
    let _ = opengl::install_if_loaded();
    if !is_vk_layer_env() {
        let _ = vulkan::install_if_loaded();
    }
}

/// The first game frame came through our hook.
#[cfg(windows)]
fn hooked(size: (u32, u32)) {
    shared::with(|s| {
        s.hooked = true;
        s.size = size;
    });
    input::set_size(size);
}

#[cfg(windows)]
fn resized(size: (u32, u32)) {
    shared::with(|s| {
        s.size = size;
        if s.connected {
            s.out.push(wire::FromGame::Resize { width: size.0, height: size.1 });
        }
    });
    input::set_size(size);
}

/// GameOverlayActivated_t, so games pause or show their cursor like they do
/// for Steam's overlay.
#[cfg(windows)]
fn post_activated(open: bool, by_user: bool) {
    const GAME_OVERLAY_ACTIVATED: i32 = 331;
    let mut g = crate::state::lock();
    let mut data = vec![0u8; 12];
    data[0] = open as u8;
    data[1] = by_user as u8;
    data[4..8].copy_from_slice(&g.app_id().to_le_bytes());
    data[8..12].copy_from_slice(&std::process::id().to_le_bytes());
    g.post(GAME_OVERLAY_ACTIVATED, data);
}

#[cfg(windows)]
mod shared {
    use super::wire::{self, FromGame, Input, ToGame};
    use super::{Frame, TexOp};
    use std::sync::{Arc, Condvar, Mutex, MutexGuard};
    use std::time::Duration;

    #[derive(Default)]
    pub struct Shared {
        pub hooked: bool,
        pub connected: bool,
        pub open: bool,
        pub size: (u32, u32),
        pub frame: Option<Arc<Frame>>,
        pub tex_ops: Vec<TexOp>,
        pub out: Vec<FromGame>,
        pub input: Vec<Input>,
        pub modifiers: u8,
        pub cursor: u8,
    }

    static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
    static WAKE: Condvar = Condvar::new();

    fn lock() -> MutexGuard<'static, Option<Shared>> {
        SHARED.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn with<R>(f: impl FnOnce(&mut Shared) -> R) -> R {
        let mut g = lock();
        f(g.get_or_insert_with(Default::default))
    }

    /// Queue input for the app and wake the pipe thread.
    pub fn push_input(modifiers: u8, e: Input) {
        with(|s| {
            s.modifiers = modifiers;
            // Only the latest pointer position matters.
            if let (Input::Move { .. }, Some(Input::Move { .. })) = (&e, s.input.last()) {
                s.input.pop();
            }
            s.input.push(e);
        });
        WAKE.notify_one();
    }

    pub fn cursor() -> u8 {
        with(|s| s.cursor)
    }

    pub fn is_open() -> bool {
        with(|s| s.open)
    }

    /// Queue an outgoing message for the app if connected.
    pub fn tell(m: FromGame) {
        let queued = with(|s| {
            if s.connected {
                s.out.push(m);
            }
            s.connected
        });
        if queued {
            WAKE.notify_one();
        }
    }

    pub fn take_for_present() -> (Vec<TexOp>, Option<Arc<Frame>>) {
        with(|s| (std::mem::take(&mut s.tex_ops), s.frame.clone()))
    }

    /// Open or close. `tell_app` is false when the app asked for it.
    pub fn set_open(open: bool, tell_app: bool, by_user: bool) {
        let changed = with(|s| {
            if s.open == open || (open && !s.connected) {
                return false;
            }
            s.open = open;
            if !open {
                // Back to the game at once, even if the app is slow to answer;
                // it sends pinned windows again in its next frame.
                s.frame = None;
            }
            if tell_app {
                s.out.push(FromGame::Opened(open));
            }
            true
        });
        if changed {
            crate::log!("overlay: {}", if open { "opened" } else { "closed" });
            super::input::capture(open);
            super::post_activated(open, by_user);
            WAKE.notify_one();
        }
    }

    /// Keep a connection to the app while the game runs.
    pub fn run(pipe: String, token: String) {
        loop {
            if !with(|s| s.hooked) {
                super::install_pending_hooks();
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            // Under Proton: a loopback socket to the Linux app.
            if let Some(addr) = pipe.strip_prefix("tcp:") {
                match std::net::TcpStream::connect(addr) {
                    Ok(s) => {
                        let _ = s.set_nodelay(true);
                        ended(serve_tcp(s, &token));
                    }
                    Err(e) => crate::log!("overlay: can't reach the app at {addr}: {e}"),
                }
            } else {
                match std::fs::OpenOptions::new().read(true).write(true).open(&pipe) {
                    Ok(f) => ended(serve(&f, &token)),
                    Err(e) => crate::log!("overlay: can't reach the app at {pipe}: {e}"),
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    fn ended(r: std::io::Result<()>) {
        crate::log!("overlay: app connection ended: {r:?}");
        set_open(false, false, false);
        with(|s| {
            s.connected = false;
            s.frame = None;
            s.input.clear();
            s.out.clear();
        });
    }

    /// Apply one message from the app.
    fn handle(msg: &[u8]) -> std::io::Result<()> {
        match ToGame::decode(msg)? {
            ToGame::Frame { pixels_per_point, cursor, set, free, meshes } => with(|s| {
                s.tex_ops.extend(set.into_iter().map(TexOp::Set));
                s.tex_ops.extend(free.into_iter().map(TexOp::Free));
                s.cursor = cursor;
                s.frame = Some(Arc::new(Frame { pixels_per_point, meshes }));
            }),
            ToGame::SetOpen(open) => set_open(open, false, false),
            ToGame::Config { overlay_mods, overlay_vk, shot_mods, shot_vk } => super::set_hotkeys(overlay_mods, overlay_vk, shot_mods, shot_vk),
            ToGame::TakeScreenshot => super::screenshot_key(),
        }
        Ok(())
    }

    /// Send what's queued for the app, then wait a little for more.
    fn send_queued(w: &mut impl std::io::Write) -> std::io::Result<()> {
        let (out, input, modifiers) = with(|s| (std::mem::take(&mut s.out), std::mem::take(&mut s.input), s.modifiers));
        for m in out {
            wire::write_message(w, &m.encode())?;
        }
        if !input.is_empty() {
            wire::write_message(w, &FromGame::Input { modifiers, events: input }.encode())?;
        }
        // Wake right away for input, else check every few ms.
        let g = lock();
        let open = g.as_ref().is_some_and(|s| s.open);
        let pending = g.as_ref().is_some_and(|s| !s.input.is_empty() || !s.out.is_empty());
        if !pending {
            let _ = WAKE.wait_timeout(g, Duration::from_millis(if open { 4 } else { 12 }));
        }
        Ok(())
    }

    /// One connection over a socket (Proton). Sockets can read and write
    /// from two threads at once: one reads the app's frames, this one sends.
    fn serve_tcp(stream: std::net::TcpStream, token: &str) -> std::io::Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (width, height) = with(|s| s.size);
        wire::write_message(&mut &stream, &FromGame::Hello { token: token.into(), pid: std::process::id(), width, height }.encode())?;
        with(|s| s.connected = true);
        crate::log!("overlay: connected to the app (loopback)");
        let mut reader = stream.try_clone()?;
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        let read = std::thread::Builder::new().name("sir-overlay-read".into()).spawn(move || {
            let r: std::io::Result<()> = (|| loop {
                handle(&wire::read_message(&mut reader)?)?;
            })();
            flag.store(true, Ordering::Release);
            WAKE.notify_one();
            r
        })?;
        let mut sent: std::io::Result<()> = Ok(());
        while !done.load(Ordering::Acquire) {
            if let Err(e) = send_queued(&mut &stream) {
                sent = Err(e);
                break;
            }
        }
        let _ = stream.shutdown(std::net::Shutdown::Both);
        let received = read.join().unwrap_or_else(|_| Err(std::io::Error::other("reader panicked")));
        sent.and(received)
    }

    fn available(f: &std::fs::File) -> std::io::Result<u32> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::Pipes::PeekNamedPipe;
        let mut n = 0u32;
        unsafe { PeekNamedPipe(HANDLE(f.as_raw_handle()), None, 0, None, Some(&mut n), None) }.map_err(std::io::Error::other)?;
        Ok(n)
    }

    /// One connection. A synchronous pipe handle can't read and write at the
    /// same time from two threads, so one thread peeks for incoming data and
    /// writes what's queued.
    fn serve(f: &std::fs::File, token: &str) -> std::io::Result<()> {
        let (width, height) = with(|s| s.size);
        wire::write_message(&mut &*f, &FromGame::Hello { token: token.into(), pid: std::process::id(), width, height }.encode())?;
        with(|s| s.connected = true);
        crate::log!("overlay: connected to the app");
        loop {
            while available(f)? >= 4 {
                handle(&wire::read_message(&mut &*f)?)?;
            }
            send_queued(&mut &*f)?;
        }
    }
}

#[cfg(not(windows))]
mod shared {
    pub fn set_open(_: bool, _: bool, _: bool) {}
}

/// Open or close the overlay from game code (e.g. ActivateGameOverlay).
/// Returns false when no in-game overlay is drawing for this game.
#[allow(dead_code)]
pub fn set_open(open: bool) -> bool {
    #[cfg(windows)]
    {
        if !shared::with(|s| s.connected) {
            return false;
        }
    }
    shared::set_open(open, true, false);
    true
}
