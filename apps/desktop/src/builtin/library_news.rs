//! Game updates feed and the in-app post reader (no browser).

use super::Library;
use egui::{Align, Align2, Color32, CornerRadius, Layout, Margin, Rect, Sense, Stroke, Ui, vec2};
use extensions::Ctx;
use i18n::t;
use model::AppId;
use std::sync::{Arc, Mutex};
use store::events::{EventKind, GameEvent};
use ui::{Theme, icons, widgets as w};

pub type EventsSlot = Arc<Mutex<Option<Arc<Vec<GameEvent>>>>>;
/// People playing a game right now, once Steam has answered.
pub type PlayersSlot = Arc<Mutex<Option<u32>>>;

/// Which post is open in the reader.
pub struct Reader {
    pub app: AppId,
    pub index: usize,
}

pub fn kind_color(t: &Theme, k: EventKind) -> Color32 {
    match k {
        EventKind::MajorUpdate => t.accent_2,
        EventKind::SmallUpdate | EventKind::Update => t.accent,
        EventKind::InGameEvent => t.in_game,
        _ => t.text_dim,
    }
}

pub fn date(unix: u64) -> String {
    ui::date(unix)
}

/// Non-empty thumbnail candidates for a news card in priority order (`capsule`, then `header`).
pub(super) fn thumb_candidates<'a>(capsule: Option<&'a str>, header: Option<&'a str>) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(2);
    for candidate in [capsule, header].into_iter().flatten() {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !out.contains(&trimmed) {
            out.push(trimmed);
        }
    }
    out
}

/// Pick the first candidate URL whose probe reports it should be shown (`Ready` or `Loading`).
/// Returns `None` when there are no candidates or every candidate failed to load.
pub(super) fn pick_visible_thumb<'a, F>(candidates: &[&'a str], mut probe: F) -> Option<&'a str>
where
    F: FnMut(&'a str) -> bool,
{
    candidates.iter().copied().find(|&u| probe(u))
}

/// Truncate preview text to at most `max_chars` Unicode scalar values, appending `…`
/// when truncated and snapping back to a word boundary when appropriate.
pub(super) fn truncate_preview(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if max_chars == 0 || trimmed.is_empty() {
        return String::new();
    }
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let limit = max_chars - 1;
    let cut_byte = trimmed.char_indices().nth(limit).map(|(i, _)| i).unwrap_or(trimmed.len());
    let next_char = trimmed[cut_byte..].chars().next();
    let mut prefix = &trimmed[..cut_byte];
    if next_char.is_some_and(|c| !c.is_whitespace()) {
        if let Some(ws) = prefix.rfind(char::is_whitespace) {
            let before_ws = &prefix[..ws];
            if !before_ws.trim_end().is_empty() && before_ws.chars().count() >= limit / 3 {
                prefix = before_ws;
            }
        }
    }
    let cleaned = prefix.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':' | '-' | '–' | '—'));
    let final_prefix = if cleaned.is_empty() { trimmed[..cut_byte].trim_end() } else { cleaned };
    if final_prefix.ends_with('…') {
        final_prefix.to_string()
    } else {
        format!("{final_prefix}…")
    }
}

pub(super) fn summary_max_rows(avail_height: f32, line_height: f32) -> usize {
    if avail_height <= 0.0 || line_height <= 0.0 {
        return 1;
    }
    ((avail_height / line_height).floor() as usize).max(1)
}

/// Render a multi-line preview summary clamped to the available vertical space,
/// ending with an ellipsis (`…`) if the wrapped text overflows.
pub(super) fn paint_summary(ui: &mut Ui, t: &Theme, summary: &str, max_bottom: f32) {
    if summary.is_empty() {
        return;
    }
    let font = w::font(13.0);
    let line_h = ui.fonts_mut(|f| f.row_height(&font));
    let avail_h = (max_bottom - ui.cursor().top()).max(0.0);
    if avail_h < line_h * 0.8 {
        return;
    }
    let max_rows = summary_max_rows(avail_h, line_h);
    let max_w = ui.available_width().max(16.0);
    let mut job = egui::text::LayoutJob::simple(summary.to_string(), font, t.text_dim, max_w);
    job.wrap.max_rows = max_rows;
    job.wrap.overflow_character = Some('…');
    let galley = ui.painter().layout_job(job);
    let pos = ui.cursor().min;
    let size = galley.size();
    ui.painter().galley(pos, galley, t.text_dim);
    ui.allocate_space(size);
}

impl Library {
    /// A game's news (shared, not copied: the page asks every frame).
    pub(super) fn events(&mut self, id: AppId) -> Option<Arc<Vec<GameEvent>>> {
        if let Some(old) = self.recent.touch(id) {
            self.events.remove(&old);
            self.players.remove(&old);
        }
        if !self.events.contains_key(&id) {
            let slot: EventsSlot = Arc::new(Mutex::new(None));
            if let (Some(rt), Some(ctx)) = (&self.rt, &self.egui) {
                let (out, ctx) = (slot.clone(), ctx.clone());
                let api = store::StoreClient::new("us", i18n::language().steam_name());
                rt.spawn(async move {
                    let items = api.events(id, 12).await.unwrap_or_else(|e| {
                        tracing::warn!("events for {id}: {e}");
                        Vec::new()
                    });
                    *out.lock().unwrap() = Some(Arc::new(items));
                    ctx.request_repaint();
                });
            }
            self.events.insert(id, slot);
        }
        self.events[&id].lock().unwrap().clone()
    }

    /// People in the game right now (Steam's count), asked again every
    /// minute while the page is open. The last number stays meanwhile.
    pub(super) fn current_players(&mut self, id: AppId) -> Option<u32> {
        const EVERY: std::time::Duration = std::time::Duration::from_secs(60);
        let (Some(rt), Some(ctx)) = (self.rt.clone(), self.egui.clone()) else { return None };
        if self.players.get(&id).is_none_or(|(asked, _)| asked.elapsed() >= EVERY) {
            let slot = self.players.get(&id).map(|(_, s)| s.clone()).unwrap_or_default();
            let (out, repaint) = (slot.clone(), ctx.clone());
            let api = store::StoreClient::new("us", i18n::language().steam_name());
            rt.spawn(async move {
                match api.current_players(id).await {
                    Ok(n) => *out.lock().unwrap() = n,
                    Err(e) => tracing::debug!("players in {id}: {e}"),
                }
                repaint.request_repaint();
            });
            self.players.insert(id, (std::time::Instant::now(), slot));
        }
        ctx.request_repaint_after(EVERY);
        *self.players[&id].1.lock().unwrap()
    }

    /// The updates feed on a game's page.
    pub(super) fn updates_feed(&mut self, ui: &mut Ui, t: &Theme, id: AppId) {
        ui.label(w::caption_text(&t, t!("UPDATES AND NEWS")));
        ui.add_space(6.0);
        let Some(events) = self.events(id) else {
            for _ in 0..3 {
                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 150.0), Sense::hover());
                w::skeleton(ui, t, r, t.corner());
                ui.add_space(10.0);
            }
            return;
        };
        if events.is_empty() {
            ui.label(w::text(t!("No news for this game yet."), 13.5, t.text_faint));
            return;
        }
        for (i, e) in events.iter().enumerate() {
            ui.label(w::caption_text(&t, &date(e.time)));
            ui.add_space(4.0);
            let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 160.0), Sense::click());
            let hover = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), 0.12);
            ui.painter().rect_filled(rect, t.corner(), w::mix(t.surface, t.surface_hover, hover));
            ui.painter().rect_stroke(rect, t.corner(), Stroke::new(1.0, t.border), egui::StrokeKind::Inside);
            let img = Rect::from_min_size(rect.min + vec2(12.0, 12.0), vec2(244.0, 136.0));
            let candidates = thumb_candidates(e.capsule.as_deref(), e.header.as_deref());
            let has_thumb = pick_visible_thumb(&candidates, |u| w::paint_cover_or_skeleton(ui, t, img, u, t.corner_small())).is_some();
            let text_left = if has_thumb { img.right() + 16.0 } else { rect.left() + 16.0 };
            let text = Rect::from_min_max(egui::pos2(text_left, rect.top() + 14.0), egui::pos2(rect.right() - 14.0, rect.bottom() - 28.0));
            let mut c = ui.new_child(egui::UiBuilder::new().max_rect(text).layout(Layout::top_down(Align::Min)));
            c.label(w::text_bold(i18n::tr_dyn(e.kind.label()).to_uppercase(), 11.0, kind_color(t, e.kind)));
            c.add(egui::Label::new(w::text_bold(&e.title, 17.0, t.text)).truncate());
            c.add_space(2.0);
            let summary = truncate_preview(&e.summary, if has_thumb { 260 } else { 380 });
            paint_summary(&mut c, t, &summary, text.bottom());
            let foot = Rect::from_min_max(egui::pos2(text.left(), rect.bottom() - 26.0), egui::pos2(text.right(), rect.bottom() - 8.0));
            let mut f = ui.new_child(egui::UiBuilder::new().max_rect(foot).layout(Layout::right_to_left(Align::Center)));
            f.label(w::text(format!("{}  {}", icons::THUMBS_UP, e.votes_up), 12.5, t.text_faint));
            f.label(w::text(format!("{}  {}", icons::CHAT, e.comments), 12.5, t.text_faint));
            if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                self.reader = Some(Reader { app: id, index: i });
            }
            ui.add_space(14.0);
        }
    }

    /// Full-window post reader with up/down navigation, like Steam's.
    pub(super) fn reader(&mut self, ui: &mut Ui, t: &Theme, _ctx: &mut Ctx) {
        let Some((app, wanted)) = self.reader.as_ref().map(|r| (r.app, r.index)) else { return };
        let Some(events) = self.events(app) else { return };
        if events.is_empty() {
            self.reader = None;
            return;
        }
        let index = wanted.min(events.len() - 1);
        let e = &events[index];
        let mut close = false;
        let mut step: i32 = 0;
        let screen = ui.ctx().content_rect();
        egui::Area::new(egui::Id::unique("news-reader"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ui.ctx(), |ui| {
                let bg = ui.allocate_rect(screen, Sense::click());
                ui.painter().rect_filled(screen, CornerRadius::ZERO, Color32::from_black_alpha(190));
                if bg.clicked() {
                    close = true;
                }
                let width = (screen.width() - 200.0).min(900.0);
                let panel = Rect::from_center_size(screen.center(), vec2(width, screen.height() - 60.0));
                ui.painter().rect_filled(panel, t.corner(), t.bg);
                ui.painter().rect_stroke(panel, t.corner(), Stroke::new(1.0, t.border), egui::StrokeKind::Inside);
                let mut c = ui.new_child(egui::UiBuilder::new().max_rect(panel.shrink(14.0)).layout(Layout::top_down(Align::Min)));
                egui::Frame::new().fill(t.surface).corner_radius(t.corner_small()).inner_margin(Margin::same(16)).show(&mut c, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(w::text_bold(i18n::tr_dyn(e.kind.label()).to_uppercase(), 11.5, kind_color(t, e.kind)));
                        ui.label(w::caption_text(&t, t!("PUBLISHED")));
                        ui.label(w::text(date(e.time), 12.0, t.text_faint));
                    });
                    ui.add(egui::Label::new(w::text_bold(&e.title, 24.0, t.accent)).wrap());
                });
                c.add_space(10.0);
                egui::ScrollArea::vertical().id_salt(("reader", app, index)).auto_shrink([false, false]).show(&mut c, |ui| {
                    let wdt = ui.available_width() - 20.0;
                    if let Some(h) = &e.header {
                        let hgt = wdt * 0.3;
                        let (r, _) = ui.allocate_exact_size(vec2(wdt, hgt), Sense::hover());
                        if !w::paint_contain(ui, r, h, Align2::CENTER_CENTER) {
                            w::skeleton(ui, t, r, t.corner_small());
                        }
                        ui.add_space(10.0);
                    }
                    crate::builtin::store::blocks(ui, t, &e.body, wdt);
                    ui.add_space(30.0);
                });
                // Side buttons: close, previous, next.
                let x = panel.right() + 16.0;
                let buttons = [(icons::X, 0, 50.0), (icons::CARET_DOWN, 1, 30.0), (icons::CARET_DOWN, 2, 30.0)];
                let mut y = panel.top();
                for (icon, kind, h) in buttons {
                    let r = Rect::from_min_size(egui::pos2(x, y), vec2(50.0, h));
                    let resp = ui.interact(r, egui::Id::unique(("reader-btn", kind)), Sense::click());
                    let enabled = match kind {
                        1 => index > 0,
                        2 => index + 1 < events.len(),
                        _ => true,
                    };
                    let fill = if resp.hovered() && enabled { t.surface_hover } else { t.raised };
                    ui.painter().rect_filled(r, t.corner_small(), fill);
                    ui.painter().rect_stroke(r, t.corner_small(), Stroke::new(1.0, t.border), egui::StrokeKind::Inside);
                    let glyph = if kind == 1 { icons::CARET_UP } else { icon };
                    ui.painter().text(r.center(), Align2::CENTER_CENTER, glyph, w::font(if kind == 0 { 24.0 } else { 16.0 }), if enabled { t.text } else { t.text_faint });
                    if resp.clicked() && enabled {
                        match kind {
                            0 => close = true,
                            1 => step = -1,
                            _ => step = 1,
                        }
                    }
                    y += h + 8.0;
                }
            });
        let keys = ui.input(|i| (i.key_pressed(egui::Key::Escape), i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::ArrowDown)));
        if keys.0 {
            close = true;
        }
        if keys.1 && index > 0 {
            step = -1;
        }
        if keys.2 && index + 1 < events.len() {
            step = 1;
        }
        if close {
            self.reader = None;
        } else if let Some(r) = &mut self.reader {
            r.index = (index as i32 + step).max(0) as usize;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_preview_leaves_short_text_unchanged() {
        assert_eq!(truncate_preview("Patch notes are live.", 260), "Patch notes are live.");
        assert_eq!(truncate_preview("  Trimmed text.  ", 260), "Trimmed text.");
        assert_eq!(truncate_preview("exact", 5), "exact");
        assert_eq!(truncate_preview("", 10), "");
        assert_eq!(truncate_preview("anything", 0), "");
        assert_eq!(truncate_preview("anything", 1), "…");
    }

    #[test]
    fn truncate_preview_appends_ellipsis_at_word_boundary() {
        let s = "To opt-in, go to Steam properties and choose the beta branch for testing.";
        assert_eq!(truncate_preview(s, 16), "To opt-in, go…");
        assert_eq!(truncate_preview(s, 12), "To opt-in…");
        assert!(truncate_preview(s, 16).chars().count() <= 16);
    }

    #[test]
    fn truncate_preview_handles_utf8_and_no_spaces() {
        assert_eq!(truncate_preview("こんにちは世界これは長いテストです", 8), "こんにちは世界…");
        assert_eq!(truncate_preview("🎮🚀🔥✨🎉🎊", 4), "🎮🚀🔥…");
        assert_eq!(truncate_preview("Already ends with ellipsis… and more", 28), "Already ends with ellipsis…");
    }

    #[test]
    fn thumb_candidates_filters_empty_and_deduplicates() {
        assert!(thumb_candidates(None, None).is_empty());
        assert!(thumb_candidates(Some(""), Some("   ")).is_empty());
        assert_eq!(thumb_candidates(Some("https://a.test/cap.jpg"), None), vec!["https://a.test/cap.jpg"]);
        assert_eq!(thumb_candidates(None, Some(" https://a.test/hdr.jpg ")), vec!["https://a.test/hdr.jpg"]);
        assert_eq!(
            thumb_candidates(Some("https://a.test/cap.jpg"), Some("https://a.test/cap.jpg")),
            vec!["https://a.test/cap.jpg"]
        );
        assert_eq!(
            thumb_candidates(Some("https://a.test/cap.jpg"), Some("https://a.test/hdr.jpg")),
            vec!["https://a.test/cap.jpg", "https://a.test/hdr.jpg"]
        );
    }

    #[test]
    fn pick_visible_thumb_collapses_when_missing_and_falls_back() {
        let none: Vec<&str> = thumb_candidates(None, None);
        assert_eq!(pick_visible_thumb(&none, |_| true), None);

        let both = thumb_candidates(Some("https://a.test/cap.jpg"), Some("https://a.test/hdr.jpg"));
        // Capsule missing -> falls back to header.
        let mut probed = Vec::new();
        let chosen = pick_visible_thumb(&both, |u| {
            probed.push(u);
            u.ends_with("hdr.jpg")
        });
        assert_eq!(chosen, Some("https://a.test/hdr.jpg"));
        assert_eq!(probed, vec!["https://a.test/cap.jpg", "https://a.test/hdr.jpg"]);

        // Both missing -> collapses slot.
        assert_eq!(pick_visible_thumb(&both, |_| false), None);

        // Capsule ready/loading -> header is not probed.
        let mut probed_once = Vec::new();
        let first = pick_visible_thumb(&both, |u| {
            probed_once.push(u);
            true
        });
        assert_eq!(first, Some("https://a.test/cap.jpg"));
        assert_eq!(probed_once, vec!["https://a.test/cap.jpg"]);
    }

    #[test]
    fn summary_max_rows_computes_at_least_one_row() {
        assert_eq!(summary_max_rows(60.0, 18.0), 3);
        assert_eq!(summary_max_rows(35.0, 18.0), 1);
        assert_eq!(summary_max_rows(0.0, 18.0), 1);
        assert_eq!(summary_max_rows(-5.0, 18.0), 1);
    }

    #[test]
    fn paint_summary_elides_overflowing_text_with_ellipsis() {
        let ctx = egui::Context::default();
        let t = Theme::default();
        let long = "To opt-in, go to the game properties in Steam, open the Betas tab, and select the public testing branch from the dropdown menu so you can try the latest balance changes.";
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), vec2(220.0, 42.0));
            let mut c = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Min)));
            paint_summary(&mut c, &t, long, rect.bottom());
        });
        let text_shapes: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(text_shapes.len(), 1);
        assert!(text_shapes[0].galley.elided, "overflowing news summary must be elided with an ellipsis");
        output.textures_delta.clear();
    }
}
