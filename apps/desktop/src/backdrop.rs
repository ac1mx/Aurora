//! Windows DWM system backdrop (Mica, Acrylic, Mica Alt) and translucent
//! surface tinting.
//!
//! On Windows 11 22H2+ this extends the DWM frame across the borderless client
//! area and configures `DWMWA_SYSTEMBACKDROP_TYPE` + `DWMWA_USE_IMMERSIVE_DARK_MODE`
//! so native glass shows through Aurora's translucent chrome and panels.
//! On older Windows builds where `DWMWA_SYSTEMBACKDROP_TYPE` is unsupported,
//! it falls back cleanly to the standard opaque window. Non-Windows targets
//! compile a zero-cost no-op controller while sharing the pure configuration
//! and color-tinting logic so everything stays unit-tested everywhere.

use egui::Color32;
use i18n::t;
use serde::{Deserialize, Serialize};
use ui::Theme;

/// Windows DWM `DWMSBT_*` constants (shared so mapping tests run on every OS).
#[allow(dead_code)]
pub const DWM_BACKDROP_NONE: i32 = 1;
#[allow(dead_code)]
pub const DWM_BACKDROP_MICA: i32 = 2;
#[allow(dead_code)]
pub const DWM_BACKDROP_ACRYLIC: i32 = 3;
#[allow(dead_code)]
pub const DWM_BACKDROP_MICA_ALT: i32 = 4;

/// Opt-in translucent window backdrop mode (Windows 11 DWM).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowBackdrop {
    #[default]
    Off,
    Mica,
    Acrylic,
    MicaAlt,
}

impl WindowBackdrop {
    #[allow(dead_code)]
    pub const ALL: [WindowBackdrop; 4] = [
        WindowBackdrop::Off,
        WindowBackdrop::Mica,
        WindowBackdrop::Acrylic,
        WindowBackdrop::MicaAlt,
    ];

    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Mica => "mica",
            Self::Acrylic => "acrylic",
            Self::MicaAlt => "mica_alt",
        }
    }

    /// Parse a backdrop mode name (case-insensitive, accepts common aliases).
    #[allow(dead_code)]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "disabled" => Some(Self::Off),
            "mica" | "mainwindow" => Some(Self::Mica),
            "acrylic" | "transient" | "transientwindow" => Some(Self::Acrylic),
            "mica_alt" | "mica-alt" | "mica alt" | "tabbed" | "tabbedwindow" => Some(Self::MicaAlt),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => t!("Off"),
            Self::Mica => t!("Mica"),
            Self::Acrylic => t!("Acrylic"),
            Self::MicaAlt => t!("Mica Alt"),
        }
    }

    /// Corresponding Win32 `DWM_SYSTEMBACKDROP_TYPE` integer value.
    #[allow(dead_code)]
    pub const fn dwm_backdrop_type(self) -> i32 {
        match self {
            Self::Off => DWM_BACKDROP_NONE,
            Self::Mica => DWM_BACKDROP_MICA,
            Self::Acrylic => DWM_BACKDROP_ACRYLIC,
            Self::MicaAlt => DWM_BACKDROP_MICA_ALT,
        }
    }
}

/// Alpha multipliers applied to root theme surfaces when a glass backdrop is
/// active so DWM's blur shows through while keeping text and cards legible.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BackdropAlphas {
    pub bg: f32,
    pub chrome: f32,
    pub surface: f32,
    pub surface_hover: f32,
}

impl BackdropAlphas {
    pub const OPAQUE: Self = Self { bg: 1.0, chrome: 1.0, surface: 1.0, surface_hover: 1.0 };
}

/// Pick surface alpha multipliers tuned for the chosen backdrop and light/dark
/// theme polarity.
pub fn backdrop_alphas(backdrop: WindowBackdrop, dark: bool) -> BackdropAlphas {
    match backdrop {
        WindowBackdrop::Off => BackdropAlphas::OPAQUE,
        WindowBackdrop::Mica => {
            if dark {
                BackdropAlphas { bg: 0.78, chrome: 0.65, surface: 0.82, surface_hover: 0.88 }
            } else {
                BackdropAlphas { bg: 0.76, chrome: 0.62, surface: 0.82, surface_hover: 0.88 }
            }
        }
        WindowBackdrop::Acrylic => {
            if dark {
                BackdropAlphas { bg: 0.68, chrome: 0.52, surface: 0.76, surface_hover: 0.84 }
            } else {
                BackdropAlphas { bg: 0.66, chrome: 0.50, surface: 0.76, surface_hover: 0.84 }
            }
        }
        WindowBackdrop::MicaAlt => {
            if dark {
                BackdropAlphas { bg: 0.74, chrome: 0.58, surface: 0.80, surface_hover: 0.86 }
            } else {
                BackdropAlphas { bg: 0.72, chrome: 0.56, surface: 0.80, surface_hover: 0.86 }
            }
        }
    }
}

/// Scale a premultiplied [`Color32`]'s alpha channel by `factor` (`0.0..=1.0`),
/// preserving its unmultiplied RGB hue and any existing theme translucency.
pub fn scale_alpha(color: Color32, factor: f32) -> Color32 {
    let factor = factor.clamp(0.0, 1.0);
    if (factor - 1.0).abs() <= f32::EPSILON {
        return color;
    }
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    let next_a = ((a as f32) * factor).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgba_unmultiplied(r, g, b, next_a)
}

/// Adjust a [`Theme`]'s background, chrome, and card surfaces for an active
/// glass backdrop. Popups/menus (`raised`), text, accents, and borders stay
/// untouched for readability. When `backdrop` is [`WindowBackdrop::Off`], the
/// theme is returned unchanged.
pub fn apply_backdrop_theme(mut theme: Theme, backdrop: WindowBackdrop) -> Theme {
    if !backdrop.is_enabled() {
        return theme;
    }
    let alphas = backdrop_alphas(backdrop, theme.dark);
    theme.bg = scale_alpha(theme.bg, alphas.bg);
    theme.chrome = scale_alpha(theme.chrome, alphas.chrome);
    theme.surface = scale_alpha(theme.surface, alphas.surface);
    theme.surface_hover = scale_alpha(theme.surface_hover, alphas.surface_hover);
    theme
}

/// Whether the glass theme is in use (set with the theme each time it changes).
static GLASS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_glass(on: bool) {
    GLASS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Only the main window has the DWM backdrop. Other windows share its
/// translucent theme, so they paint this solid base first; without it their
/// surfaces blend with black and light themes turn grey.
pub fn solid_base(ui: &egui::Ui, theme: &Theme) {
    if GLASS.load(std::sync::atomic::Ordering::Relaxed) {
        ui.painter().rect_filled(ui.max_rect(), egui::CornerRadius::ZERO, opaque(theme.bg));
    }
}

fn opaque(color: Color32) -> Color32 {
    let [r, g, b, _] = color.to_srgba_unmultiplied();
    Color32::from_rgb(r, g, b)
}

#[cfg(windows)]
mod imp {
    use super::WindowBackdrop;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmExtendFrameIntoClientArea,
        DwmSetWindowAttribute,
    };
    use windows_sys::Win32::UI::Controls::MARGINS;
    use windows_sys::core::BOOL;

    pub struct BackdropController {
        hwnd: HWND,
        applied: Option<(WindowBackdrop, bool)>,
        ever_enabled: bool,
        supported: bool,
    }

    impl BackdropController {
        pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
            let hwnd = cc
                .window_handle()
                .ok()
                .and_then(|h| match h.as_raw() {
                    RawWindowHandle::Win32(w) => Some(w.hwnd.get() as *mut c_void),
                    _ => None,
                })
                .unwrap_or(std::ptr::null_mut());
            Self {
                hwnd,
                applied: None,
                ever_enabled: false,
                supported: !hwnd.is_null(),
            }
        }

        pub fn is_active(&self, backdrop: WindowBackdrop) -> bool {
            self.supported && backdrop.is_enabled()
        }

        pub fn sync(&mut self, backdrop: WindowBackdrop, dark: bool) {
            if self.hwnd.is_null() {
                return;
            }
            if self.applied == Some((backdrop, dark)) {
                return;
            }
            // Leave the default opaque window completely untouched until the
            // user opts into a backdrop.
            if !backdrop.is_enabled() && !self.ever_enabled {
                self.applied = Some((backdrop, dark));
                return;
            }
            if !self.supported && backdrop.is_enabled() {
                self.applied = Some((backdrop, dark));
                return;
            }

            let dark_val: BOOL = i32::from(dark);
            // SAFETY: `self.hwnd` is the live main eframe window handle for the
            // lifetime of `SteamApp`, and `dark_val` is a valid `BOOL` buffer.
            unsafe {
                let _ = DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                    (&raw const dark_val).cast::<c_void>(),
                    std::mem::size_of::<BOOL>() as u32,
                );
            }

            let margins = if backdrop.is_enabled() {
                MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 }
            } else {
                MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 0, cyBottomHeight: 0 }
            };
            // SAFETY: `self.hwnd` is valid and `margins` lives for the call.
            let margin_hr = unsafe { DwmExtendFrameIntoClientArea(self.hwnd, &raw const margins) };
            if margin_hr < 0 && backdrop.is_enabled() {
                tracing::info!(
                    "Windows DwmExtendFrameIntoClientArea failed (HRESULT 0x{:08X}); keeping opaque window",
                    margin_hr as u32
                );
                self.supported = false;
                self.applied = Some((backdrop, dark));
                return;
            }

            let backdrop_val: i32 = backdrop.dwm_backdrop_type();
            // SAFETY: `self.hwnd` is valid and `backdrop_val` is a valid `i32`.
            let backdrop_hr = unsafe {
                DwmSetWindowAttribute(
                    self.hwnd,
                    DWMWA_SYSTEMBACKDROP_TYPE as u32,
                    (&raw const backdrop_val).cast::<c_void>(),
                    std::mem::size_of::<i32>() as u32,
                )
            };
            if backdrop_hr < 0 && backdrop.is_enabled() {
                tracing::info!(
                    "Windows DWM system backdrop unavailable (HRESULT 0x{:08X}); falling back to standard opaque window",
                    backdrop_hr as u32
                );
                // Revert extended glass margins so older Windows builds stay crisp.
                let zero = MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 0, cyBottomHeight: 0 };
                // SAFETY: `self.hwnd` is valid and `zero` lives for the call.
                unsafe {
                    let _ = DwmExtendFrameIntoClientArea(self.hwnd, &raw const zero);
                }
                self.supported = false;
            } else if backdrop.is_enabled() {
                self.ever_enabled = true;
            }

            self.applied = Some((backdrop, dark));
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::WindowBackdrop;

    pub struct BackdropController;

    impl BackdropController {
        pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
            Self
        }

        pub fn is_active(&self, _backdrop: WindowBackdrop) -> bool {
            false
        }

        pub fn sync(&mut self, _backdrop: WindowBackdrop, _dark: bool) {}
    }
}

pub use imp::BackdropController;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_backdrop_is_off() {
        assert_eq!(WindowBackdrop::default(), WindowBackdrop::Off);
        assert!(!WindowBackdrop::Off.is_enabled());
        assert!(WindowBackdrop::Mica.is_enabled());
        assert!(WindowBackdrop::Acrylic.is_enabled());
        assert!(WindowBackdrop::MicaAlt.is_enabled());
    }

    #[test]
    fn parse_handles_canonical_names_and_aliases() {
        assert_eq!(WindowBackdrop::parse("off"), Some(WindowBackdrop::Off));
        assert_eq!(WindowBackdrop::parse("None"), Some(WindowBackdrop::Off));
        assert_eq!(WindowBackdrop::parse("mica"), Some(WindowBackdrop::Mica));
        assert_eq!(WindowBackdrop::parse(" MICA "), Some(WindowBackdrop::Mica));
        assert_eq!(WindowBackdrop::parse("acrylic"), Some(WindowBackdrop::Acrylic));
        assert_eq!(WindowBackdrop::parse("mica_alt"), Some(WindowBackdrop::MicaAlt));
        assert_eq!(WindowBackdrop::parse("mica-alt"), Some(WindowBackdrop::MicaAlt));
        assert_eq!(WindowBackdrop::parse("Mica Alt"), Some(WindowBackdrop::MicaAlt));
        assert_eq!(WindowBackdrop::parse("tabbed"), Some(WindowBackdrop::MicaAlt));
        assert_eq!(WindowBackdrop::parse("unknown"), None);
    }

    #[test]
    fn serde_round_trip_all_variants() {
        for mode in WindowBackdrop::ALL {
            let json = serde_json::to_string(&mode).expect("serialize backdrop");
            assert_eq!(json, format!("\"{}\"", mode.as_str()));
            let parsed: WindowBackdrop = serde_json::from_str(&json).expect("deserialize backdrop");
            assert_eq!(parsed, mode);
        }
    }

    #[test]
    fn dwm_backdrop_constants_match_win32_spec() {
        assert_eq!(WindowBackdrop::Off.dwm_backdrop_type(), 1);
        assert_eq!(WindowBackdrop::Mica.dwm_backdrop_type(), 2);
        assert_eq!(WindowBackdrop::Acrylic.dwm_backdrop_type(), 3);
        assert_eq!(WindowBackdrop::MicaAlt.dwm_backdrop_type(), 4);
    }

    #[test]
    fn scale_alpha_preserves_rgb_and_scales_opacity() {
        let solid = Color32::from_rgb(0x1A, 0x21, 0x29);
        assert_eq!(scale_alpha(solid, 1.0), solid);

        let half = scale_alpha(solid, 0.5);
        let [r, g, b, a] = half.to_srgba_unmultiplied();
        // Premultiplied 8-bit Color32 round-trip can differ by at most 1 LSB per channel.
        assert!(r.abs_diff(0x1A) <= 1 && g.abs_diff(0x21) <= 1 && b.abs_diff(0x29) <= 1, "got ({r}, {g}, {b})");
        assert_eq!(a, 128);

        // Existing partial alpha is scaled proportionally rather than overwritten.
        let translucent = Color32::from_rgba_unmultiplied(100, 150, 200, 200);
        let scaled = scale_alpha(translucent, 0.5);
        assert_eq!(scaled.to_srgba_unmultiplied()[3], 100);
    }

    #[test]
    fn solid_base_restores_the_theme_color() {
        let base = Theme::default();
        let glass = apply_backdrop_theme(base.clone(), WindowBackdrop::Acrylic);
        let (a, b) = (opaque(glass.bg), base.bg);
        assert_eq!(a.a(), 255);
        assert!(a.r().abs_diff(b.r()) <= 1 && a.g().abs_diff(b.g()) <= 1 && a.b().abs_diff(b.b()) <= 1, "{a:?} {b:?}");
    }

    #[test]
    fn apply_backdrop_theme_leaves_off_untouched() {
        let base = Theme::default();
        assert_eq!(apply_backdrop_theme(base.clone(), WindowBackdrop::Off), base);
    }

    #[test]
    fn apply_backdrop_theme_makes_root_surfaces_translucent_and_keeps_popups_opaque() {
        let base = Theme::nevko();
        for mode in [WindowBackdrop::Mica, WindowBackdrop::Acrylic, WindowBackdrop::MicaAlt] {
            let themed = apply_backdrop_theme(base.clone(), mode);
            assert!(themed.bg.a() < base.bg.a(), "{mode:?} bg should be translucent");
            assert!(themed.chrome.a() < base.chrome.a(), "{mode:?} chrome should be translucent");
            assert!(themed.surface.a() < base.surface.a(), "{mode:?} surface should be translucent");
            assert!(themed.surface_hover.a() < base.surface_hover.a(), "{mode:?} surface_hover should be translucent");
            // Chrome should let more glass through than the main content area.
            assert!(themed.chrome.a() < themed.bg.a(), "{mode:?} chrome should be more translucent than bg");
            // Popups, text, and accents stay opaque for crisp readability.
            assert_eq!(themed.raised, base.raised);
            assert_eq!(themed.text, base.text);
            assert_eq!(themed.accent, base.accent);
        }

        // Acrylic should be more translucent than Mica.
        let mica = apply_backdrop_theme(base.clone(), WindowBackdrop::Mica);
        let acrylic = apply_backdrop_theme(base, WindowBackdrop::Acrylic);
        assert!(acrylic.bg.a() < mica.bg.a());
        assert!(acrylic.chrome.a() < mica.chrome.a());
    }
}
