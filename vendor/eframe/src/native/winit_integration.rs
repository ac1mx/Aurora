use std::{sync::Arc, time::Instant};

use winit::{
    event_loop::ActiveEventLoop,
    window::{Window, WindowId},
};

use egui::ViewportId;
#[cfg(feature = "accesskit")]
use egui_winit::accesskit_winit;

/// Returns `true` if the window is invisible or minimized.
///
/// These windows don't receive `RedrawRequested` events on Windows,
/// so they need special handling to keep processing viewport commands.
pub fn is_invisible_or_minimized(window: &Window) -> bool {
    window.is_visible() == Some(false) || window.is_minimized() == Some(true)
}

/// On Mac, a minimized window uses up all CPU:
/// <https://github.com/emilk/egui/issues/325>
///
/// On Windows, an invisible window also uses up all CPU:
/// <https://github.com/emilk/egui/issues/7776>
pub fn sleep_if_invisible_or_minimized(window: Option<&Window>) {
    if window.is_some_and(is_invisible_or_minimized) {
        profiling::scope!("minimized_sleep");
        std::thread::sleep(core::time::Duration::from_millis(10));
    }
}

/// What [`WinitApp::run_ui_and_paint`] runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassMode {
    /// Run [`crate::App::logic`], plus the ui and painting if the viewport is visible.
    Full,

    /// Run only [`crate::App::logic`]: no egui pass and no painting.
    ///
    /// Used when the window was asked to redraw, but the windowing system hasn't let it
    /// (e.g. a Wayland compositor withholding frame callbacks from a hidden window).
    LogicOnly,
}

/// Create an egui context, restoring it from storage if possible.
pub fn create_egui_context(storage: Option<&dyn crate::Storage>) -> egui::Context {
    profiling::function_scope!();

    pub const IS_DESKTOP: bool = cfg!(any(
        target_os = "freebsd",
        target_os = "linux",
        target_os = "macos",
        target_os = "openbsd",
        target_os = "windows",
    ));

    let egui_ctx = egui::Context::default();

    egui_ctx.set_embed_viewports(!IS_DESKTOP);

    egui_ctx.options_mut(|o| {
        // eframe supports multi-pass (Context::request_discard).
        #[expect(clippy::unwrap_used)]
        {
            o.max_passes = 2.try_into().unwrap();
        }
    });

    let memory = crate::native::epi_integration::load_egui_memory(storage).unwrap_or_default();
    egui_ctx.memory_mut(|mem| *mem = memory);

    egui_ctx
}

/// The custom even `eframe` uses with the [`winit`] event loop.
#[derive(Debug)]
pub enum UserEvent {
    /// A repaint is requested.
    RequestRepaint {
        /// What to repaint.
        viewport_id: ViewportId,

        /// When to repaint.
        when: Instant,

        /// What the cumulative pass number was when the repaint was _requested_.
        cumulative_pass_nr: u64,
    },

    /// A request related to [`accesskit`](https://accesskit.dev/).
    #[cfg(feature = "accesskit")]
    AccessKitActionRequest(accesskit_winit::Event),
}

#[cfg(feature = "accesskit")]
impl From<accesskit_winit::Event> for UserEvent {
    fn from(inner: accesskit_winit::Event) -> Self {
        Self::AccessKitActionRequest(inner)
    }
}

pub trait WinitApp {
    fn egui_ctx(&self) -> Option<&egui::Context>;

    fn window(&self, window_id: WindowId) -> Option<Arc<Window>>;

    fn window_id_from_viewport_id(&self, id: ViewportId) -> Option<WindowId>;

    /// Whether this viewport can run a frame without a native window.
    fn is_detached(&self, _id: ViewportId) -> bool {
        false
    }

    fn run_detached(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _id: ViewportId,
    ) -> crate::Result<EventResult> {
        Ok(EventResult::Wait)
    }

    fn save(&mut self);

    fn save_and_destroy(&mut self);

    fn run_ui_and_paint(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        mode: PassMode,
    ) -> crate::Result<EventResult>;

    fn suspended(&mut self, event_loop: &ActiveEventLoop) -> crate::Result<EventResult>;

    fn resumed(&mut self, event_loop: &ActiveEventLoop) -> crate::Result<EventResult>;

    fn device_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        device_id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) -> crate::Result<EventResult>;

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: winit::event::WindowEvent,
    ) -> crate::Result<EventResult>;

    #[cfg(feature = "accesskit")]
    fn on_accesskit_event(&mut self, event: accesskit_winit::Event) -> crate::Result<EventResult>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventResult {
    Wait,

    /// Causes a synchronous repaint inside the event handler. This should only
    /// be used in special situations if the window must be repainted while
    /// handling a specific event. This occurs on Windows when handling resizes.
    ///
    /// `RepaintNow` creates a new frame synchronously, and should therefore
    /// only be used for extremely urgent repaints.
    RepaintNow(WindowId),

    /// Queues a repaint for once the event loop handles its next redraw. Exists
    /// so that multiple input events can be handled in one frame. Does not
    /// cause any delay like `RepaintNow`.
    RepaintNext(WindowId),

    RepaintAt(WindowId, Instant),

    /// Repaint the detached root independently of winit redraw events.
    RepaintDetachedRoot(Instant),

    /// The root window has been dropped. Retire its native redraw deadlines.
    RootDetached(WindowId),

    /// Clean up and exit immediately when there is no root window to destroy.
    CloseAndExit,

    /// Causes a save of the client state when the persistence feature is enabled.
    Save,

    /// Starts the process of ending eframe execution whilst allowing for proper
    /// clean up of resources.
    ///
    /// # Warning
    /// This event **must** occur before [`Exit`] to correctly exit eframe code.
    /// If in doubt, return this event.
    ///
    /// [`Exit`]: [EventResult::Exit]
    CloseRequested,

    /// The event loop will exit, now.
    /// The correct circumstance to return this event is in response to a winit "Destroyed" event.
    ///
    /// # Warning
    /// The [`CloseRequested`] **must** occur before this event to ensure that winit
    /// is able to remove any open windows. Otherwise the window(s) will remain open
    /// until the program terminates.
    ///
    /// [`CloseRequested`]: EventResult::CloseRequested
    Exit,
}

#[cfg(feature = "accesskit")]
pub(crate) fn on_accesskit_window_event(
    egui_winit: &mut egui_winit::State,
    window_id: WindowId,
    event: &accesskit_winit::WindowEvent,
) -> EventResult {
    match event {
        accesskit_winit::WindowEvent::InitialTreeRequested => {
            egui_winit.egui_ctx().enable_accesskit();
            // Because we can't provide the initial tree synchronously
            // (because that would require the activation handler to access
            // the same mutable state as the winit event handler), some
            // AccessKit platform adapters will use a placeholder tree
            // until we send the first tree update. To minimize the possible
            // bad effects of that workaround, repaint and send the tree
            // immediately.
            EventResult::RepaintNow(window_id)
        }
        accesskit_winit::WindowEvent::ActionRequested(request) => {
            egui_winit.on_accesskit_action_request(request.clone());
            // As a form of user input, accessibility actions should cause
            // a repaint, but not until the next regular frame.
            EventResult::RepaintNext(window_id)
        }
        accesskit_winit::WindowEvent::AccessibilityDeactivated => {
            egui_winit.egui_ctx().disable_accesskit();
            // Disabling AccessKit support should have no visible effect,
            // so there's no need to repaint.
            EventResult::Wait
        }
    }
}

/// Build a synthetic primary-button release for `viewport_id` using that
/// viewport's own pointer state.
pub(crate) fn primary_release_event(
    egui_ctx: &egui::Context,
    viewport_id: ViewportId,
) -> egui::Event {
    let (pos, modifiers) = egui_ctx.input_for(viewport_id, |i| {
        (
            i.pointer.latest_pos().unwrap_or(egui::Pos2::ZERO),
            i.modifiers,
        )
    });
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers,
    }
}

/// Build release events for any pointer buttons `egui` still thinks are down
/// in `viewport_id`.
pub(crate) fn stuck_pointer_release_events(
    egui_ctx: &egui::Context,
    viewport_id: ViewportId,
) -> Vec<egui::Event> {
    const BUTTONS: [egui::PointerButton; 5] = [
        egui::PointerButton::Primary,
        egui::PointerButton::Secondary,
        egui::PointerButton::Middle,
        egui::PointerButton::Extra1,
        egui::PointerButton::Extra2,
    ];
    let (pos, modifiers, down) = egui_ctx.input_for(viewport_id, |i| {
        (
            i.pointer.latest_pos().unwrap_or(egui::Pos2::ZERO),
            i.modifiers,
            BUTTONS.map(|b| i.pointer.button_down(b)),
        )
    });
    BUTTONS
        .into_iter()
        .zip(down)
        .filter_map(|(button, is_down)| {
            is_down.then_some(egui::Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers,
            })
        })
        .collect()
}

/// Prepend a far-away move to synthetic releases, so egui ends the press
/// without treating it as a click on the pressed widget. The releases carry the
/// real position, so sliders and hover don't jump.
fn without_click(mut releases: Vec<egui::Event>) -> Vec<egui::Event> {
    if let Some(egui::Event::PointerButton { pos, .. }) = releases.first() {
        let away = *pos + egui::Vec2::splat(10_000.0);
        releases.insert(0, egui::Event::PointerMoved(away));
    }
    releases
}

/// Synthesize a primary-button release after `StartDrag` / `BeginResize` hands
/// pointer tracking over to the compositor/WM, which otherwise swallows the OS
/// mouse-up and leaves egui thinking the button is still held (emilk/egui#7959).
pub(crate) fn release_primary_after_wm_drag(
    egui_ctx: &egui::Context,
    egui_winit: &mut egui_winit::State,
    viewport_id: ViewportId,
) {
    let event = primary_release_event(egui_ctx, viewport_id);
    let events = without_click(vec![event]);
    egui_winit.egui_input_mut().events.extend(events);
    egui_ctx.request_repaint_of(viewport_id);
}

/// Release any pointer buttons egui still thinks are pressed when the window
/// loses focus, so focus theft mid-click cannot leave a drag stuck.
pub(crate) fn release_stuck_pointer_buttons(
    egui_ctx: &egui::Context,
    egui_winit: &mut egui_winit::State,
    viewport_id: ViewportId,
) {
    let events = without_click(stuck_pointer_release_events(egui_ctx, viewport_id));
    if !events.is_empty() {
        egui_winit.egui_input_mut().events.extend(events);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_release_helpers_read_target_viewport_not_root() {
        let ctx = egui::Context::default();
        let child_id = ViewportId::from_hash_of("friends-child");
        let root_pos = egui::pos2(12.0, 34.0);
        let child_pos = egui::pos2(240.0, 180.0);

        let mut root_out = ctx.run_ui(
            egui::RawInput {
                viewport_id: ViewportId::ROOT,
                events: vec![egui::Event::PointerMoved(root_pos)],
                ..Default::default()
            },
            |_| {},
        );
        root_out.textures_delta.clear();

        let mut child_out = ctx.run_ui(
            egui::RawInput {
                viewport_id: child_id,
                viewports: [
                    (ViewportId::ROOT, egui::ViewportInfo::default()),
                    (child_id, egui::ViewportInfo { parent: Some(ViewportId::ROOT), ..Default::default() }),
                ].into_iter().collect(),
                events: vec![
                    egui::Event::PointerMoved(child_pos),
                    egui::Event::PointerButton {
                        pos: child_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |_| {},
        );
        child_out.textures_delta.clear();

        assert!(stuck_pointer_release_events(&ctx, ViewportId::ROOT).is_empty());
        assert_eq!(
            stuck_pointer_release_events(&ctx, child_id),
            vec![egui::Event::PointerButton {
                pos: child_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }]
        );
        assert_eq!(
            primary_release_event(&ctx, child_id),
            egui::Event::PointerButton {
                pos: child_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }
        );
    }

    /// Press a button, release it with `release`'s events: (clicked, still down).
    fn press_then(release: impl Fn(Vec<egui::Event>) -> Vec<egui::Event>) -> (bool, bool) {
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::pos2(20.0, 20.0), egui::vec2(100.0, 30.0));
        let pos = rect.center();
        let frame = |events| {
            let mut clicked = false;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let id = egui::Id::unique("btn");
                    clicked = ui.interact(rect, id, egui::Sense::click()).clicked();
                },
            );
            out.textures_delta.clear();
            clicked
        };
        frame(vec![egui::Event::PointerMoved(pos)]);
        frame(vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }]);
        let clicked = frame(release(stuck_pointer_release_events(&ctx, ViewportId::ROOT)));
        assert_eq!(ctx.input(|i| i.pointer.latest_pos()), Some(pos));
        (clicked, ctx.input(|i| i.pointer.any_down()))
    }

    #[test]
    fn losing_focus_mid_press_does_not_click() {
        // A plain release would click the button.
        assert_eq!(press_then(|events| events), (true, false));
        assert_eq!(press_then(without_click), (false, false));
    }
}
