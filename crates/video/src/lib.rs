//! Native trailer playback: no web view, no external player.
//!
//! - Streams HLS (fMP4 segments, what Steam serves for trailers) or plain MP4
//!   (Steam's microtrailers) over HTTP, a few segments ahead.
//! - Decodes H.264 and AAC with Windows Media Foundation (built into Windows),
//!   or on Linux with the system's `ffmpeg` program (`ffdec`).
//! - Plays audio through WASAPI, or PulseAudio/PipeWire on Linux (`pulse`);
//!   its clock drives A/V sync (a wall clock when there's no audio).
//! - Hands frames to egui as a texture; [`widget`] draws a Steam-like player.
//!
//! Threads: a tokio task downloads, one thread decodes video into a short
//! frame queue, one decodes and plays audio. The UI picks the frame for the
//! current clock in [`Player::poll`] and asks egui to repaint when the next
//! one is due, so a paused player costs nothing.

pub mod hls;
pub mod live;
pub mod mp4;
pub mod proxy;
pub mod widget;
mod yuv;

mod engine;
#[cfg(not(windows))]
mod ffdec;
#[cfg(windows)]
mod mf;
#[cfg(not(windows))]
mod pulse;
#[cfg(windows)]
mod wasapi;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Whether video decoding is available on this platform.
pub fn supported() -> bool {
    #[cfg(windows)]
    {
        true
    }
    #[cfg(not(windows))]
    {
        ffdec::available()
    }
}

/// What to play.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// HLS master or media playlist.
    Hls(String),
    /// A plain MP4 file.
    Mp4(String),
}

impl Source {
    pub fn url(&self) -> &str {
        match self {
            Source::Hls(u) | Source::Mp4(u) => u,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub autoplay: bool,
    pub muted: bool,
    /// 0..=1
    pub volume: f32,
    pub looping: bool,
    /// Starting quality: the smallest variant at least this wide (pixels).
    pub width: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self { autoplay: true, muted: false, volume: 0.7, looping: false, width: 1280 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Nothing to show yet.
    Loading,
    /// Waiting for data mid-playback.
    Buffering,
    Playing,
    Paused,
    Ended,
    Failed,
}

/// One quality of an HLS stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quality {
    pub width: u32,
    pub height: u32,
}

/// How long the UI may go without polling before playback pauses itself
/// (page hidden, window minimized).
const UNSEEN: Duration = Duration::from_millis(500);
/// Download this far ahead of the play position.
const AHEAD: f64 = 30.0;
/// Decoded frames kept ready.
const MAX_FRAMES: usize = 4;

pub(crate) struct Seg {
    pub url: String,
    pub start: f64,
    pub dur: f64,
}

/// The segments of one stream.
pub(crate) struct Plan {
    pub init: Option<String>,
    pub segs: Vec<Seg>,
    /// A whole plain MP4 file as the only segment.
    pub single: bool,
}

impl Plan {
    fn from_media(m: hls::Media) -> Self {
        let mut t = 0.0;
        let segs = m
            .segments
            .into_iter()
            .map(|(url, dur)| {
                let s = Seg { url, start: t, dur };
                t += dur;
                s
            })
            .collect();
        Plan { init: m.init, segs, single: false }
    }
    pub fn index_at(&self, t: f64) -> usize {
        if self.single {
            return 0;
        }
        self.segs.iter().rposition(|s| s.start <= t + 1e-3).unwrap_or(0)
    }
    pub fn init_url(&self) -> &str {
        self.init.as_deref().unwrap_or_else(|| self.segs.first().map(|s| s.url.as_str()).unwrap_or(""))
    }
    fn end(&self) -> f64 {
        self.segs.last().map(|s| s.start + s.dur).unwrap_or(0.0)
    }
}

pub(crate) struct Frame {
    pub pts: f64,
    pub image: egui::ColorImage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Audio {
    /// Not known yet whether there's audio.
    Pending,
    /// The audio thread runs the clock.
    On,
    /// No audio: the UI runs a wall clock.
    Off,
}

pub(crate) struct St {
    /// Bumped on every seek / quality switch; workers restart when it changes.
    pub epoch: u64,
    pub target: f64,
    /// Playlists loaded.
    pub ready: bool,
    pub video: Option<Arc<Plan>>,
    pub audio_plan: Option<Arc<Plan>>,
    pub duration: f64,
    pub variants: Vec<hls::Variant>,
    pub variant: usize,
    /// None = pick by `width`.
    pub manual: Option<usize>,
    pub width: u32,
    pub cache: HashMap<String, Arc<Vec<u8>>>,

    pub frames: VecDeque<Frame>,
    /// Recycled RGBA frame buffers returned after GPU upload to avoid 8 MiB
    /// `mmap`/page-fault cycles every frame (above Linux's 128 KiB mmap threshold).
    pub free_px: Vec<Vec<egui::Color32>>,
    /// A frame was decoded since the last restart.
    pub has_frame: bool,
    pub video_eos: bool,

    pub audio: Audio,
    pub audio_eos: bool,

    /// Clock: `clock` seconds at `clock_at`, advancing if `running`.
    pub clock: f64,
    pub clock_at: Instant,
    pub running: bool,

    pub paused: bool,
    pub auto_paused: bool,
    pub last_poll: Instant,
    pub volume: f32,
    pub muted: bool,
    pub looping: bool,
    pub error: Option<String>,
}

impl St {
    /// Start over from `t`: workers drop what they have and seek.
    pub fn restart(&mut self, t: f64) {
        self.epoch += 1;
        self.target = t.max(0.0);
        if self.duration > 0.0 {
            self.target = self.target.min((self.duration - 0.05).max(0.0));
        }
        self.frames.clear();
        self.free_px.clear();
        self.has_frame = false;
        self.video_eos = false;
        self.audio_eos = false;
        self.clock = self.target;
        self.clock_at = Instant::now();
        self.running = false;
    }
}

pub(crate) struct Shared {
    pub m: Mutex<St>,
    pub cv: Condvar,
    pub stop: AtomicBool,
    pub epoch: AtomicU64,
    pub ctx: egui::Context,
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, St> {
        self.m.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }
    /// Wake workers and the UI after a state change.
    pub fn notify(&self) {
        self.cv.notify_all();
    }
    pub fn repaint(&self) {
        self.ctx.request_repaint();
    }
    pub fn wait<'a>(&self, g: MutexGuard<'a, St>, ms: u64) -> MutexGuard<'a, St> {
        self.cv.wait_timeout(g, Duration::from_millis(ms)).map(|r| r.0).unwrap_or_else(|e| e.into_inner().0)
    }
    /// Downloaded bytes of `url`, waiting for them. None if stopped, or if
    /// `epoch` is given and playback restarted meanwhile.
    pub fn wait_data(&self, url: &str, epoch: Option<u64>) -> Option<Arc<Vec<u8>>> {
        let mut st = self.lock();
        loop {
            if self.stopped() || epoch.is_some_and(|g| g != st.epoch) {
                return None;
            }
            if let Some(d) = st.cache.get(url) {
                return Some(d.clone());
            }
            st = self.wait(st, 100);
        }
    }
    pub fn fail(&self, msg: impl Into<String>) {
        let msg = msg.into();
        tracing::warn!("video: {msg}");
        self.lock().error.get_or_insert(msg);
        self.notify();
        self.repaint();
    }
}

/// A playing (or paused) video. Dropping it stops everything.
pub struct Player {
    sh: Arc<Shared>,
    tex: Option<egui::TextureHandle>,
    /// Generation of the frame in `tex`.
    shown_epoch: u64,
    shown_pts: f64,
    pos: f64,
    status: Status,
    ended_flag: bool,
    /// Full screen requested (the widget shows it).
    pub fullscreen: bool,
    pub(crate) ui: widget::UiState,
}

impl Player {
    pub fn new(rt: &tokio::runtime::Handle, ctx: &egui::Context, source: Source, opts: Options) -> Self {
        let now = Instant::now();
        let st = St {
            epoch: 0,
            target: 0.0,
            ready: false,
            video: None,
            audio_plan: None,
            duration: 0.0,
            variants: Vec::new(),
            variant: 0,
            manual: None,
            width: opts.width,
            cache: HashMap::new(),
            frames: VecDeque::new(),
            free_px: Vec::new(),
            has_frame: false,
            video_eos: false,
            audio: Audio::Pending,
            audio_eos: false,
            clock: 0.0,
            clock_at: now,
            running: false,
            paused: !opts.autoplay,
            auto_paused: false,
            last_poll: now,
            volume: opts.volume.clamp(0.0, 1.0),
            muted: opts.muted,
            looping: opts.looping,
            error: None,
        };
        let sh = Arc::new(Shared { m: Mutex::new(st), cv: Condvar::new(), stop: AtomicBool::new(false), epoch: AtomicU64::new(0), ctx: ctx.clone() });
        rt.spawn(download(sh.clone(), source));
        #[cfg(not(windows))]
        let decoder = ffdec::available();
        #[cfg(windows)]
        let decoder = true;
        if !decoder {
            sh.fail(i18n::t!("Trailers need FFmpeg. Install the ffmpeg package, then restart Aurora."));
        } else {
            let (a, b) = (sh.clone(), sh.clone());
            let ok = std::thread::Builder::new().name("video-decode".into()).spawn(move || engine::video_thread(a)).is_ok()
                && std::thread::Builder::new().name("video-audio".into()).spawn(move || engine::audio_thread(b)).is_ok();
            if !ok {
                sh.fail("could not start decoder threads");
            }
        }
        Self { sh, tex: None, shown_epoch: u64::MAX, shown_pts: 0.0, pos: 0.0, status: Status::Loading, ended_flag: false, fullscreen: false, ui: Default::default() }
    }

    /// Advance playback to now: picks the frame for the clock, uploads it and
    /// schedules the next repaint. Call once per frame while visible.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let mut st = self.sh.lock();
        let away = now.duration_since(st.last_poll) > UNSEEN;
        st.last_poll = now;
        st.auto_paused = false;
        let want = !st.paused;

        // The clock.
        let mut clock = st.clock;
        match st.audio {
            Audio::On => {
                if st.running {
                    clock += now.duration_since(st.clock_at).as_secs_f64().min(0.06);
                }
            }
            Audio::Off => {
                if st.running {
                    if !away {
                        clock += now.duration_since(st.clock_at).as_secs_f64();
                    }
                    let starved = st.frames.is_empty() && !st.video_eos;
                    st.clock = clock;
                    st.clock_at = now;
                    if !want || starved {
                        st.running = false;
                    }
                } else if want && st.ready && (st.has_frame || st.video_eos) && !st.frames.is_empty() {
                    st.running = true;
                    st.clock_at = now;
                }
            }
            Audio::Pending => {}
        }
        if st.duration > 0.0 {
            clock = clock.min(st.duration);
        }

        // The frame for this moment: the newest one that is due. Right after a
        // restart show the first one at once (a preview while paused/buffering).
        let mut pick: Option<Frame> = None;
        let fresh = self.shown_epoch != st.epoch;
        while let Some(f) = st.frames.front() {
            if fresh && pick.is_none() || f.pts <= clock + 0.004 {
                if let Some(prev) = pick.take() {
                    if st.free_px.len() < 4 {
                        st.free_px.push(prev.image.pixels);
                    }
                }
                pick = st.frames.pop_front();
                if fresh {
                    break;
                }
            } else {
                break;
            }
        }
        if pick.is_some() {
            self.sh.notify();
        }
        let epoch = st.epoch;
        let next_due = st.frames.front().map(|f| f.pts - clock);

        let ended = st.ready && st.audio != Audio::Pending && st.video_eos && st.frames.is_empty() && (st.audio == Audio::Off || st.audio_eos);
        if ended && st.looping && st.error.is_none() {
            st.restart(0.0);
            self.sh.epoch.store(st.epoch, Ordering::Relaxed);
            self.sh.notify();
        } else if ended && !self.ended_flag && self.status != Status::Ended {
            tracing::debug!("video: ended at {clock:.2}");
            self.ended_flag = true;
        }
        self.pos = if ended { st.duration.max(clock) } else { clock };
        let stuck = !st.running && st.frames.is_empty() && !ended;
        self.status = if st.error.is_some() && (!st.has_frame || stuck) {
            Status::Failed
        } else if ended && !st.looping {
            Status::Ended
        } else if self.tex.is_none() {
            Status::Loading
        } else if st.paused {
            Status::Paused
        } else if !st.running && st.error.is_none() {
            Status::Buffering
        } else {
            Status::Playing
        };
        drop(st);

        if let Some(f) = pick {
            self.shown_epoch = epoch;
            self.shown_pts = f.pts;
            match &mut self.tex {
                Some(t) if t.size() == f.image.size => t.set_partial([0, 0], f.image, egui::TextureOptions::LINEAR),
                Some(t) => t.set(f.image, egui::TextureOptions::LINEAR),
                None => self.tex = Some(ctx.load_texture("video-frame", f.image, egui::TextureOptions::LINEAR)),
            }
        }

        let after = match self.status {
            Status::Playing => Some(next_due.unwrap_or(0.01).clamp(0.004, 0.05)),
            Status::Loading | Status::Buffering => Some(0.1),
            _ => None,
        };
        if let Some(s) = after {
            let d = Duration::from_secs_f64(s);
            // The main window's pass also paints the full-screen window.
            ctx.request_repaint_after_for(d, egui::ViewportId::ROOT);
        }
    }

    /// The current picture and its size in pixels.
    pub fn texture(&self) -> Option<(egui::TextureId, egui::Vec2)> {
        self.tex.as_ref().map(|t| (t.id(), t.size_vec2()))
    }

    pub fn status(&self) -> Status {
        self.status
    }
    /// Seconds into the video.
    pub fn position(&self) -> f64 {
        self.pos
    }
    pub fn duration(&self) -> f64 {
        self.sh.lock().duration
    }
    /// False once it's known there's no sound (or no audio device).
    pub fn has_audio(&self) -> bool {
        self.sh.lock().audio != Audio::Off
    }
    pub fn error(&self) -> Option<String> {
        self.sh.lock().error.clone()
    }

    /// End of the downloaded stretch from the play position, in seconds.
    pub fn buffered(&self) -> f64 {
        let st = self.sh.lock();
        let Some(v) = st.video.clone() else { return 0.0 };
        if v.single {
            return if st.cache.contains_key(&v.segs[0].url) { st.duration } else { 0.0 };
        }
        let mut end = self.pos;
        let mut i = v.index_at(self.pos);
        while let Some(s) = v.segs.get(i) {
            let have_audio = st.audio_plan.as_ref().is_none_or(|a| a.segs.get(a.index_at(s.start + 0.01)).is_none_or(|x| st.cache.contains_key(&x.url)));
            if !st.cache.contains_key(&s.url) || !have_audio {
                break;
            }
            end = s.start + s.dur;
            i += 1;
        }
        end
    }

    /// True once, when playback reached the end (not when looping).
    pub fn take_ended(&mut self) -> bool {
        std::mem::take(&mut self.ended_flag)
    }

    pub fn is_paused(&self) -> bool {
        self.sh.lock().paused
    }
    pub fn play(&mut self) {
        tracing::debug!("video: play ({:?})", self.status);
        let mut st = self.sh.lock();
        if self.status == Status::Ended {
            st.restart(0.0);
            self.sh.epoch.store(st.epoch, Ordering::Relaxed);
        }
        st.paused = false;
        drop(st);
        self.sh.notify();
        self.sh.repaint();
    }
    pub fn pause(&mut self) {
        tracing::debug!("video: pause");
        self.sh.lock().paused = true;
        self.sh.notify();
        self.sh.repaint();
    }
    pub fn toggle(&mut self) {
        if self.status == Status::Ended || self.is_paused() { self.play() } else { self.pause() }
    }
    pub fn seek(&mut self, t: f64) {
        tracing::debug!("video: seek to {t:.2}");
        let mut st = self.sh.lock();
        st.restart(t);
        self.sh.epoch.store(st.epoch, Ordering::Relaxed);
        drop(st);
        self.ended_flag = false;
        self.pos = t;
        self.sh.notify();
        self.sh.repaint();
    }
    pub fn volume(&self) -> f32 {
        self.sh.lock().volume
    }
    pub fn muted(&self) -> bool {
        self.sh.lock().muted
    }
    pub fn set_volume(&mut self, v: f32) {
        self.sh.lock().volume = engine::clamp_gain(v);
        self.sh.notify();
    }
    pub fn set_muted(&mut self, m: bool) {
        self.sh.lock().muted = m;
        self.sh.notify();
    }
    pub fn set_looping(&mut self, l: bool) {
        self.sh.lock().looping = l;
    }

    /// Available qualities, smallest first (empty for plain MP4).
    pub fn qualities(&self) -> Vec<Quality> {
        self.sh.lock().variants.iter().map(|v| Quality { width: v.width, height: v.height }).collect()
    }
    /// (current variant index, chosen manually?)
    pub fn quality(&self) -> (usize, bool) {
        let st = self.sh.lock();
        (st.variant, st.manual.is_some())
    }
    /// Pick a quality, or None for automatic (by the displayed width).
    pub fn set_quality(&mut self, q: Option<usize>) {
        self.sh.lock().manual = q;
    }
    /// The width the video is shown at, in physical pixels (automatic quality).
    pub fn set_display_width(&mut self, px: u32) {
        let mut st = self.sh.lock();
        if st.width != px {
            st.width = px;
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.sh.stop.store(true, Ordering::Relaxed);
        self.sh.notify();
    }
}

/// The smallest variant at least `width` wide (the largest if none is).
fn pick_variant(vs: &[hls::Variant], width: u32) -> usize {
    vs.iter().position(|v| v.width >= width.saturating_sub(16)).unwrap_or(vs.len().saturating_sub(1))
}

// ---------------------------------------------------------------- download

/// Byte-range part size: big segments come in parallel parts, which is
/// much faster when the CDN or a proxy limits each connection.
const PART: u64 = 384 * 1024;
/// Segments downloaded at the same time.
const PARALLEL: usize = 3;
/// Maximum size for a single downloaded segment or playlist/MP4 asset (256 MiB).
const MAX_MEDIA_BYTES: usize = 256 * 1024 * 1024;
/// Maximum concurrent byte-range requests across a single `get()`.
const MAX_RANGE_CONCURRENCY: usize = 6;

fn is_public_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || a == 0
        || (a == 100 && (b & 0b1100_0000) == 64)
        || (a == 198 && (b & 0b1111_1110) == 18)
        || a >= 240)
}

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_public_ipv4(v4),
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                return is_public_ipv4(v4);
            }
            let segs = v6.segments();
            !((segs[0] & 0xfe00) == 0xfc00
                || (segs[0] & 0xffc0) == 0xfe80
                || (segs[0] == 0x2001 && segs[1] == 0x0db8))
        }
    }
}

fn is_allowed_trusted_cdn_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let [a, _, _, _] = ip.octets();
    !(ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_unspecified()
        || a == 0
        || a >= 240)
}

fn is_allowed_trusted_cdn_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_allowed_trusted_cdn_ipv4(v4),
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            if let Some(v4) = v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
                return is_allowed_trusted_cdn_ipv4(v4);
            }
            let segs = v6.segments();
            (segs[0] & 0xffc0) != 0xfe80
        }
    }
}

fn validate_media_url(url: &reqwest::Url) -> Result<(), String> {
    if !matches!(url.scheme(), "https" | "http") {
        return Err("unsupported media scheme".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("media URL cannot carry credentials".into());
    }
    let Some(host) = url.host_str() else {
        return Err("media URL missing host".into());
    };
    let clean = host.trim_end_matches('.');
    let unbracketed = clean.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(clean);
    if proxy::configured().is_proxy_host(unbracketed) {
        return Err("blocked media from the proxy itself".into());
    }
    if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() {
        if !is_public_ip(ip) {
            return Err("blocked non-public media IP".into());
        }
        return Ok(());
    }
    let lower = unbracketed.to_ascii_lowercase();
    if lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return Err("blocked local media hostname".into());
    }
    Ok(())
}

fn is_trusted_steam_cdn_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || h.starts_with('.') || h.contains("..") {
        return false;
    }
    matches!(
        h.as_str(),
        "steamusercontent-a.akamaihd.net"
            | "steamuserimages-a.akamaihd.net"
            | "steamcdn-a.akamaihd.net"
            | "steamvideo-a.akamaihd.net"
            | "media.steampowered.com"
            | "cdn.steampowered.com"
            | "video.steampowered.com"
            | "steamcommunity.com"
    ) || h.ends_with(".steamusercontent.com")
        || h.ends_with(".steamstatic.com")
}

fn is_trusted_https_steam_cdn_url(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.host_str().is_some_and(is_trusted_steam_cdn_host)
}

fn resolve_public_addrs(host: &str) -> Result<Vec<std::net::SocketAddr>, String> {
    use std::net::ToSocketAddrs;
    let mut out = Vec::new();
    for addr in (host, 0).to_socket_addrs().map_err(|e| e.to_string())? {
        if !is_public_ip(addr.ip()) {
            tracing::warn!("video: blocked non-public DNS resolution for {host} -> {}", addr.ip());
            return Err("blocked non-public media DNS resolution".into());
        }
        out.push(addr);
    }
    if out.is_empty() {
        return Err("DNS returned no addresses".into());
    }
    Ok(out)
}

/// Resolver for trusted HTTPS Steam CDN hosts: allows non-public IPs such as
/// TUN `fake-ip` pools (`198.18.0.0/15`, `fc00::/18`) because TLS certificate
/// validation binds the connection to the Steam CDN hostname. Non-trusted
/// hosts still go through `resolve_public_addrs` as defense in depth.
fn resolve_trusted_cdn_addrs(host: &str) -> Result<Vec<std::net::SocketAddr>, String> {
    if !is_trusted_steam_cdn_host(host) {
        return resolve_public_addrs(host);
    }
    use std::net::ToSocketAddrs;
    let mut out = Vec::new();
    for addr in (host, 0).to_socket_addrs().map_err(|e| e.to_string())? {
        if !is_allowed_trusted_cdn_ip(addr.ip()) {
            tracing::warn!("video: blocked disallowed DNS resolution for trusted CDN {host} -> {}", addr.ip());
            return Err("blocked disallowed media DNS resolution".into());
        }
        out.push(addr);
    }
    if out.is_empty() {
        return Err("DNS returned no addresses".into());
    }
    Ok(out)
}

struct PublicDnsResolver;

impl reqwest::dns::Resolve for PublicDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = tokio::task::spawn_blocking(move || proxy::configured().resolve(&host).unwrap_or_else(|| resolve_public_addrs(&host)))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .map_err(|e| Box::new(std::io::Error::new(std::io::ErrorKind::PermissionDenied, e)) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

struct TrustedSteamCdnDnsResolver;

impl reqwest::dns::Resolve for TrustedSteamCdnDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = tokio::task::spawn_blocking(move || proxy::configured().resolve(&host).unwrap_or_else(|| resolve_trusted_cdn_addrs(&host)))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .map_err(|e| Box::new(std::io::Error::new(std::io::ErrorKind::PermissionDenied, e)) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

#[derive(Clone)]
struct HttpClients {
    public: reqwest::Client,
    trusted_https: reqwest::Client,
}

impl HttpClients {
    fn build() -> Self {
        let public_redirect = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                tracing::warn!("video: blocked redirect (too many redirects) to {}", attempt.url());
                return attempt.error("too many redirects");
            }
            if let Err(err) = validate_media_url(attempt.url()) {
                tracing::warn!("video: blocked redirect to {}: {err}", attempt.url());
                return attempt.error(err);
            }
            if let Some(origin) = attempt.previous().first() {
                if origin.scheme() == "https" && attempt.url().scheme() != "https" {
                    tracing::warn!("video: blocked HTTPS-to-HTTP redirect from {origin} to {}", attempt.url());
                    return attempt.error("refusing HTTPS-to-HTTP media redirect");
                }
                if origin.host_str().is_some_and(is_trusted_steam_cdn_host)
                    && !attempt.url().host_str().is_some_and(is_trusted_steam_cdn_host)
                {
                    tracing::warn!("video: blocked redirect off Steam CDN from {origin} to {}", attempt.url());
                    return attempt.error("refusing redirect off Steam CDN");
                }
            }
            attempt.follow()
        });
        let trusted_redirect = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                tracing::warn!("video: blocked Steam CDN redirect (too many redirects) to {}", attempt.url());
                return attempt.error("too many redirects");
            }
            if let Err(err) = validate_media_url(attempt.url()) {
                tracing::warn!("video: blocked Steam CDN redirect to {}: {err}", attempt.url());
                return attempt.error(err);
            }
            if !is_trusted_https_steam_cdn_url(attempt.url()) {
                tracing::warn!("video: blocked redirect off trusted HTTPS Steam CDN to {}", attempt.url());
                return attempt.error("refusing redirect off trusted HTTPS Steam CDN");
            }
            attempt.follow()
        });
        let public = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(15))
            .redirect(public_redirect)
            .dns_resolver(Arc::new(PublicDnsResolver))
            .build()
            .unwrap_or_default();
        let trusted_https = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(15))
            .https_only(true)
            .redirect(trusted_redirect)
            .dns_resolver(Arc::new(TrustedSteamCdnDnsResolver))
            .build()
            .unwrap_or_default();
        Self { public, trusted_https }
    }

    fn for_url(&self, url: &reqwest::Url) -> &reqwest::Client {
        if is_trusted_https_steam_cdn_url(url) {
            &self.trusted_https
        } else {
            &self.public
        }
    }
}

/// Parse `Content-Range: bytes <start>-<end>/<total>` into `(start, end, total)`.
fn parse_content_range(header: &str) -> Option<(u64, u64, u64)> {
    let rest = header.trim().strip_prefix("bytes ")?;
    let (span, total) = rest.split_once('/')?;
    let (start, end) = span.split_once('-')?;
    let (s, e, t) = (start.trim().parse::<u64>().ok()?, end.trim().parse::<u64>().ok()?, total.trim().parse::<u64>().ok()?);
    (s <= e && e < t).then_some((s, e, t))
}

/// One request (optionally a byte range), retried. Returns the body and the
/// full size when the server answered with a range.
async fn fetch(
    http: &HttpClients,
    sh: &Shared,
    url: &str,
    range: Option<(u64, u64)>,
    require_partial: bool,
    enforce_public_ip: bool,
) -> Result<(Vec<u8>, Option<u64>), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
    if enforce_public_ip {
        if let Err(err) = validate_media_url(&parsed) {
            tracing::warn!("video: blocked media URL {url}: {err}");
            return Err(err);
        }
    }
    let client = http.for_url(&parsed);
    let mut last = String::new();
    for attempt in 0..4u32 {
        if sh.stopped() {
            return Err("stopped".into());
        }
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(400 << attempt)).await;
        }
        let mut req = client.get(parsed.clone());
        if let Some((a, b)) = range {
            req = req.header(reqwest::header::RANGE, format!("bytes={a}-{b}"));
        }
        match req.send().await.and_then(|r| r.error_for_status()) {
            Ok(mut r) => {
                if enforce_public_ip
                    && r.remote_addr().filter(|a| !proxy::configured().contains(*a)).is_some_and(|a| {
                        if is_trusted_https_steam_cdn_url(r.url()) {
                            !is_allowed_trusted_cdn_ip(a.ip())
                        } else {
                            !is_public_ip(a.ip())
                        }
                    })
                {
                    if let Some(addr) = r.remote_addr() {
                        tracing::warn!("video: blocked response from non-public IP {addr} for {url}");
                    }
                    return Err("blocked non-public media host".into());
                }
                let is_partial = r.status() == reqwest::StatusCode::PARTIAL_CONTENT;
                if require_partial && !is_partial {
                    return Err("expected 206 Partial Content for range request".into());
                }
                let (total, max_body) = if is_partial {
                    let cr = r
                        .headers()
                        .get(reqwest::header::CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_content_range)
                        .ok_or_else(|| "invalid Content-Range header".to_string())?;
                    if cr.2 > MAX_MEDIA_BYTES as u64 {
                        return Err("Content-Range total exceeds 256 MiB limit".into());
                    }
                    if let Some((a, b)) = range {
                        let expected_end = b.min(cr.2.saturating_sub(1));
                        if cr.0 != a || cr.1 != expected_end {
                            return Err("Content-Range does not match requested byte range".into());
                        }
                    }
                    let expected_len = (cr.1 - cr.0 + 1) as usize;
                    (Some(cr.2), expected_len.min(MAX_MEDIA_BYTES))
                } else {
                    (None, MAX_MEDIA_BYTES)
                };
                if r.content_length().is_some_and(|n| n > max_body as u64) {
                    return Err("video response exceeds allowed byte limit".into());
                }
                let mut body = Vec::new();
                loop {
                    match r.chunk().await {
                        Ok(Some(chunk)) => {
                            if body.len().saturating_add(chunk.len()) > max_body {
                                return Err("video response exceeds allowed byte limit".into());
                            }
                            body.extend_from_slice(&chunk);
                        }
                        Ok(None) => {
                            if is_partial && body.len() != max_body {
                                return Err("truncated range response".into());
                            }
                            return Ok((body, total));
                        }
                        Err(e) => {
                            last = e.to_string();
                            break;
                        }
                    }
                }
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(last)
}

/// A whole file: the first part tells the size, the rest come in parallel.
async fn get(http: HttpClients, sh: Arc<Shared>, url: String) -> Result<Vec<u8>, String> {
    get_with_policy(http, sh, url, true).await
}

async fn get_with_policy(http: HttpClients, sh: Arc<Shared>, url: String, enforce_public_ip: bool) -> Result<Vec<u8>, String> {
    let started = Instant::now();
    let (mut body, total) = fetch(&http, &sh, &url, Some((0, PART - 1)), false, enforce_public_ip).await?;
    if let Some(total) = total.filter(|t| *t > PART) {
        if total > MAX_MEDIA_BYTES as u64 {
            return Err("Content-Range total exceeds 256 MiB limit".into());
        }
        let sem = Arc::new(tokio::sync::Semaphore::new(MAX_RANGE_CONCURRENCY));
        let mut parts = Vec::new();
        let mut a = PART;
        while a < total {
            let b = (a + PART).min(total) - 1;
            let (h, s, u, sem) = (http.clone(), sh.clone(), url.clone(), sem.clone());
            parts.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await.map_err(|e| e.to_string())?;
                fetch(&h, &s, &u, Some((a, b)), true, enforce_public_ip).await.map(|r| r.0)
            }));
            a = b + 1;
        }
        body.reserve((total as usize).saturating_sub(body.len()).min(MAX_MEDIA_BYTES));
        let mut iter = parts.into_iter();
        while let Some(p) = iter.next() {
            let chunk = match p.await.map_err(|e| e.to_string()).and_then(|r| r) {
                Ok(c) => c,
                Err(e) => {
                    for rest in iter {
                        rest.abort();
                    }
                    return Err(e);
                }
            };
            if body.len().saturating_add(chunk.len()) > MAX_MEDIA_BYTES {
                for rest in iter {
                    rest.abort();
                }
                return Err("video response exceeds 256 MiB limit".into());
            }
            body.extend(chunk);
        }
    }
    tracing::debug!("video: {} bytes in {:?}: {url}", body.len(), started.elapsed());
    Ok(body)
}

async fn text(http: &HttpClients, sh: &Arc<Shared>, url: &str) -> Result<String, String> {
    get(http.clone(), sh.clone(), url.to_string()).await.map(|b| String::from_utf8_lossy(&b).into_owned())
}

async fn media_plan(http: &HttpClients, sh: &Arc<Shared>, url: &str) -> Result<Plan, String> {
    Ok(Plan::from_media(hls::parse_media(&text(http, sh, url).await?, url)))
}

/// Load the playlists, then keep the next stretch of segments downloaded.
async fn download(sh: Arc<Shared>, source: Source) {
    // One client pair for all players: later trailers reuse warm connections.
    static HTTP: std::sync::OnceLock<HttpClients> = std::sync::OnceLock::new();
    let http = HTTP.get_or_init(HttpClients::build).clone();
    if let Err(e) = load(&http, &sh, &source).await {
        if !sh.stopped() {
            sh.fail(e);
        }
        return;
    }
    let mut inflight = tokio::task::JoinSet::new();
    let mut busy: HashMap<String, tokio::task::AbortHandle> = HashMap::new();
    while !sh.stopped() {
        // Quality switch.
        let switch = {
            let st = sh.lock();
            // Automatic quality only goes up (e.g. for full screen): going
            // back down would rebuffer for nothing.
            let want = st.manual.unwrap_or_else(|| pick_variant(&st.variants, st.width).max(st.variant)).min(st.variants.len().saturating_sub(1));
            (!st.variants.is_empty() && want != st.variant).then(|| (want, st.variants[want].url.clone()))
        };
        if let Some((i, url)) = switch {
            match media_plan(&http, &sh, &url).await {
                Ok(plan) => {
                    let mut st = sh.lock();
                    let old: Vec<String> = st.video.iter().flat_map(|p| p.segs.iter().map(|s| s.url.clone()).chain(p.init.clone())).collect();
                    for u in old {
                        st.cache.remove(&u);
                    }
                    st.video = Some(Arc::new(plan));
                    st.variant = i;
                    let at = st.clock;
                    st.restart(at);
                    sh.epoch.store(st.epoch, Ordering::Relaxed);
                    drop(st);
                    sh.notify();
                }
                Err(e) => tracing::warn!("video: quality switch: {e}"),
            }
            continue;
        }

        // What to fetch next, and what to keep.
        let (todo, keep) = {
            let st = sh.lock();
            let pos = st.clock.max(st.target.min(st.clock + AHEAD));
            let mut todo: Vec<(f64, String)> = Vec::new();
            let mut keep: HashSet<String> = HashSet::new();
            for plan in [&st.video, &st.audio_plan].into_iter().flatten() {
                if let Some(i) = &plan.init {
                    keep.insert(i.clone());
                    if !st.cache.contains_key(i) {
                        todo.push((-1.0, i.clone()));
                    }
                }
                let i0 = plan.index_at(pos);
                if let Some(prev) = i0.checked_sub(1).and_then(|i| plan.segs.get(i)) {
                    keep.insert(prev.url.clone());
                }
                for s in plan.segs.iter().skip(i0) {
                    if s.start > pos + AHEAD && keep.len() > 3 {
                        break;
                    }
                    keep.insert(s.url.clone());
                    if !st.cache.contains_key(&s.url) {
                        todo.push((s.start, s.url.clone()));
                    }
                }
            }
            todo.sort_by(|a, b| a.0.total_cmp(&b.0));
            todo.dedup_by(|a, b| a.1 == b.1);
            (todo, keep)
        };
        sh.lock().cache.retain(|k, _| keep.contains(k));
        // Drop downloads nobody needs any more (after a seek), start new ones.
        busy.retain(|u, h| {
            let k = keep.contains(u);
            if !k {
                h.abort();
            }
            k
        });
        let free = PARALLEL.saturating_sub(busy.len());
        let start: Vec<String> = todo.into_iter().map(|(_, u)| u).filter(|u| !busy.contains_key(u)).take(free).collect();
        for url in start {
            let (h, s, u) = (http.clone(), sh.clone(), url.clone());
            let handle = inflight.spawn(async move {
                let r = get(h, s, u.clone()).await;
                (u, r)
            });
            busy.insert(url, handle);
        }
        if inflight.is_empty() {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        let Ok(Some(Ok((url, r)))) = tokio::time::timeout(Duration::from_millis(250), inflight.join_next()).await else { continue };
        busy.remove(&url);
        let mut st = sh.lock();
        match r {
            Ok(bytes) => {
                st.cache.insert(url, Arc::new(bytes));
            }
            Err(e) if !sh.stopped() => {
                st.error.get_or_insert(format!("download failed: {e}"));
            }
            Err(_) => {}
        }
        let failed = st.error.is_some();
        drop(st);
        sh.notify();
        sh.repaint();
        if failed {
            tracing::warn!("video: giving up on downloads");
            return;
        }
    }
}

async fn load(http: &HttpClients, sh: &Arc<Shared>, source: &Source) -> Result<(), String> {
    let (video, audio, variants, variant) = match source {
        Source::Mp4(url) => {
            let plan = Arc::new(Plan { init: None, segs: vec![Seg { url: url.clone(), start: 0.0, dur: 0.0 }], single: true });
            (plan.clone(), Some(plan), Vec::new(), 0)
        }
        Source::Hls(url) => {
            let body = text(http, sh, url).await?;
            if hls::is_master(&body) {
                let variants = hls::parse_master(&body, url);
                if variants.is_empty() {
                    return Err("empty playlist".into());
                }
                let i = {
                    let st = sh.lock();
                    st.manual.unwrap_or_else(|| pick_variant(&variants, st.width)).min(variants.len() - 1)
                };
                let (video, audio) = tokio::join!(media_plan(http, sh, &variants[i].url), async {
                    match &variants[i].audio {
                        Some(a) => Some(media_plan(http, sh, a).await),
                        None => None,
                    }
                });
                let video = video?;
                let audio = audio.transpose()?.map(Arc::new);
                let video = Arc::new(video);
                let audio = audio.or_else(|| Some(video.clone()));
                (video, audio, variants, i)
            } else {
                let plan = Arc::new(Plan::from_media(hls::parse_media(&body, url)));
                (plan.clone(), Some(plan), Vec::new(), 0)
            }
        }
    };
    let mut st = sh.lock();
    if !video.single {
        st.duration = video.end();
    }
    st.video = Some(video);
    st.audio_plan = audio;
    st.variants = variants;
    st.variant = variant;
    st.ready = true;
    drop(st);
    sh.notify();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn test_shared() -> Arc<Shared> {
        let now = Instant::now();
        let st = St {
            epoch: 0,
            target: 0.0,
            ready: false,
            video: None,
            audio_plan: None,
            duration: 0.0,
            variants: Vec::new(),
            variant: 0,
            manual: None,
            width: 1280,
            cache: HashMap::new(),
            frames: VecDeque::new(),
            free_px: Vec::new(),
            has_frame: false,
            video_eos: false,
            audio: Audio::Pending,
            audio_eos: false,
            clock: 0.0,
            clock_at: now,
            running: false,
            paused: true,
            auto_paused: false,
            last_poll: now,
            volume: 0.7,
            muted: false,
            looping: false,
            error: None,
        };
        Arc::new(Shared {
            m: Mutex::new(st),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            ctx: egui::Context::default(),
        })
    }

    #[tokio::test]
    async fn content_range_underflow_and_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().unwrap();
                let mut req = [0u8; 2048];
                let n = sock.read(&mut req).unwrap_or(0);
                let req_s = String::from_utf8_lossy(&req[..n]);
                let first_line = req_s.lines().next().unwrap_or("");
                if first_line.contains("/huge") {
                    let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/300000000\r\nContent-Length: 4\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.write_all(b"abcd");
                } else if first_line.contains("/malformed") {
                    let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-499999/450000\r\nContent-Length: 500000\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.write_all(&vec![b'a'; 500_000]);
                } else if req_s.to_ascii_lowercase().contains("range: bytes=0-") {
                    let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-393215/450000\r\nContent-Length: 393216\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.write_all(&vec![b'a'; 393_216]);
                } else {
                    let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 393216-449999/450000\r\nContent-Length: 56784\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.write_all(&vec![b'b'; 56_784]);
                }
            }
        });

        let raw = reqwest::Client::new();
        let http = HttpClients { public: raw.clone(), trusted_https: raw };
        let sh = test_shared();
        // Production get() must reject loopback URLs (SSRF).
        let ssrf = get(http.clone(), sh.clone(), format!("http://{addr}/ok")).await;
        assert!(ssrf.is_err(), "loopback media URL must be rejected");

        // Valid multi-part range download assembles exact bytes.
        let ok = get_with_policy(http.clone(), sh.clone(), format!("http://{addr}/ok"), false).await.unwrap();
        assert_eq!(ok.len(), 450_000);

        // Malformed Content-Range (end >= total) must be rejected cleanly.
        let bad = get_with_policy(http.clone(), sh.clone(), format!("http://{addr}/malformed"), false).await;
        assert!(bad.is_err(), "malformed Content-Range must be rejected");

        // total > 256 MiB must fail cleanly.
        let huge = get_with_policy(http, sh, format!("http://{addr}/huge"), false).await;
        assert!(huge.is_err(), "Content-Range total > 256 MiB must be rejected");
        srv.join().unwrap();
    }

    #[test]
    fn trusted_https_steam_cdn_media_policy() {
        for trusted in [
            "https://video.fastly.steamstatic.com/store_trailers/1/hls_master.m3u8",
            "https://video.fastly.steamstatic.com:443/store_trailers/1/hls_master.m3u8",
            "https://video.akamai.steamstatic.com/store_trailers/1/hls_master.m3u8",
            "https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/440/movie.mp4",
            "https://steamvideo-a.akamaihd.net/store_trailers/1/movie.mp4",
            "https://media.steampowered.com/apps/440/movie.mp4",
        ] {
            let url = reqwest::Url::parse(trusted).unwrap();
            assert!(is_trusted_https_steam_cdn_url(&url), "expected trusted HTTPS Steam CDN: {trusted}");
        }
        for untrusted in [
            "http://video.fastly.steamstatic.com/store_trailers/1/hls_master.m3u8",
            "https://video.fastly.steamstatic.com:8443/store_trailers/1/hls_master.m3u8",
            "https://evil-steamstatic.com/movie.mp4",
            "https://198.18.0.1/movie.mp4",
            "https://127.0.0.1/movie.mp4",
        ] {
            let url = reqwest::Url::parse(untrusted).unwrap();
            assert!(!is_trusted_https_steam_cdn_url(&url), "must not treat as trusted HTTPS Steam CDN: {untrusted}");
        }
        assert!(!is_trusted_steam_cdn_host("foo..steamstatic.com"));
        for allowed_ip in ["1.1.1.1", "198.18.0.1", "100.64.0.1", "10.0.0.1", "192.168.1.1", "fc00::1", "fd12::1"] {
            let ip: std::net::IpAddr = allowed_ip.parse().unwrap();
            assert!(is_allowed_trusted_cdn_ip(ip), "expected allowed trusted CDN IP: {allowed_ip}");
        }
        for blocked_ip in ["127.0.0.1", "::1", "::ffff:127.0.0.1", "169.254.169.254", "fe80::1", "0.0.0.0", "::", "224.0.0.1", "255.255.255.255"] {
            let ip: std::net::IpAddr = blocked_ip.parse().unwrap();
            assert!(!is_allowed_trusted_cdn_ip(ip), "must reject disallowed trusted CDN IP: {blocked_ip}");
        }
        assert!(resolve_public_addrs("198.18.0.1").is_err());
        assert!(resolve_trusted_cdn_addrs("198.18.0.1").is_err());
        assert!(resolve_trusted_cdn_addrs("127.0.0.1").is_err());
    }
}
