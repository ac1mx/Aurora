//! Note that this file contains code very similar to [`super::wgpu_integration`].
//! When making changes to one you often also want to apply it to the other.
//!
//! This is also very complex code, and not very pretty.
//! There is a bunch of improvements we could do,
//! like removing a bunch of `unwraps`.

#![expect(clippy::undocumented_unsafe_blocks)]
#![expect(clippy::unwrap_used)]

use core::{cell::RefCell, num::NonZeroU32};
use std::{rc::Rc, sync::Arc, time::Instant};

use egui_winit::ActionRequested;
use glutin::{
    config::GlConfig as _,
    context::NotCurrentGlContext as _,
    display::GetGlDisplay as _,
    prelude::{GlDisplay as _, PossiblyCurrentGlContext as _},
    surface::GlSurface as _,
};
use raw_window_handle::HasWindowHandle as _;
use winit::{
    event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
    window::{Window, WindowId},
};

use ahash::HashMap;
use egui::{
    DeferredViewportUiCallback, ImmediateViewport, OrderedViewportIdMap, ViewportBuilder,
    ViewportClass, ViewportId, ViewportIdPair, ViewportInfo, ViewportOutput,
};
#[cfg(feature = "accesskit")]
use egui_winit::accesskit_winit;
use log::warn;

use super::{
    epi_integration, event_loop_context,
    winit_integration::{EventResult, PassMode, UserEvent, WinitApp, create_egui_context},
};
use crate::epaint::textures::TexturesDelta;
use crate::{
    App, AppCreator, CreationContext, NativeOptions, Result, Storage,
    native::{
        epi_integration::EpiIntegration,
        winit_integration::{is_invisible_or_minimized, sleep_if_invisible_or_minimized},
    },
};

// ----------------------------------------------------------------------------
// Types:

pub struct GlowWinitApp<'app> {
    repaint_proxy: Arc<egui::mutex::Mutex<EventLoopProxy<UserEvent>>>,
    app_name: String,
    native_options: NativeOptions,
    running: Option<GlowWinitRunning<'app>>,

    // Note that since this `AppCreator` is FnOnce we are currently unable to support
    // re-initializing the `GlowWinitRunning` state on Android if the application
    // suspends and resumes.
    app_creator: Option<AppCreator<'app>>,

    /// An optional pre-existing egui context. If `Some`, it is used instead of
    /// creating a new one via [`create_egui_context`]. Taken during initialization.
    egui_ctx: Option<egui::Context>,
}

/// State that is initialized when the application is first starts running via
/// a Resumed event. On Android this ensures that any graphics state is only
/// initialized once the application has an associated `SurfaceView`.
struct GlowWinitRunning<'app> {
    integration: EpiIntegration,
    app: Box<dyn 'app + App>,

    // These needs to be shared with the immediate viewport renderer, hence the Rc/Arc/RefCells:
    glutin: Rc<RefCell<GlutinWindowContext>>,

    // NOTE: one painter shared by all viewports.
    painter: Rc<RefCell<egui_glow::Painter>>,

    /// Any not yet applied deltas for this app.
    pending_deltas: TexturesDelta,

    #[cfg(feature = "accesskit")]
    accesskit_proxy: EventLoopProxy<UserEvent>,
}

impl Drop for GlowWinitRunning<'_> {
    fn drop(&mut self) {
        // Avoid debug panic when dropping unapplied deltas on teardown
        self.pending_deltas.clear();
    }
}

/// This struct will contain both persistent and temporary glutin state.
///
/// Platform Quirks:
/// * Microsoft Windows: requires that we create a window before opengl context.
/// * Android: window and surface should be destroyed when we receive a suspend event. recreate on resume event.
///
/// winit guarantees that we will get a Resumed event on startup on all platforms.
/// * Before Resumed event: `gl_config`, `gl_context` can be created at any time. on windows, a window must be created to get `gl_context`.
/// * Resumed: `gl_surface` will be created here. `window` will be re-created here for android.
/// * Suspended: on android, we drop window + surface.  on other platforms, we don't get Suspended event.
///
/// The setup is divided between the `new` fn and `on_resume` fn. we can just assume that `on_resume` is a continuation of
/// `new` fn on all platforms. only on android, do we get multiple resumed events because app can be suspended.
struct GlutinWindowContext {
    egui_ctx: egui::Context,

    swap_interval: glutin::surface::SwapInterval,
    gl_config: glutin::config::Config,

    max_texture_side: Option<usize>,

    /// Passed on to each [`egui_winit::State`]. See [`NativeOptions::clipboard_shortcuts`].
    clipboard_shortcuts: bool,

    current_gl_context: Option<glutin::context::PossiblyCurrentContext>,
    not_current_gl_context: Option<glutin::context::NotCurrentContext>,

    /// The viewport whose `gl_surface` the context was last made current with.
    ///
    /// `None` if the context is not current, or if that surface has since been dropped.
    ///
    /// We track this ourselves instead of only asking glutin's `Surface::is_current`,
    /// because on Windows (WGL) that only checks if the _context_ is current, ignoring the surface.
    /// With several viewports sharing one context, that gives the wrong answer.
    /// See <https://github.com/emilk/egui/issues/4289>.
    current_viewport: Option<ViewportId>,

    viewports: OrderedViewportIdMap<Viewport>,
    viewport_from_window: HashMap<WindowId, ViewportId>,
    window_from_viewport: OrderedViewportIdMap<WindowId>,

    focused_viewport: Option<ViewportId>,

    /// Only present for a native Wayland display.
    wayland_root: Option<WaylandRoot>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RootAttachment {
    #[default]
    Attached,
    Detached,
}

#[derive(Default)]
struct WaylandRoot {
    attachment: RootAttachment,
    requested_visibility: Option<bool>,
    /// The unmaximized size in winit logical pixels, before egui zoom.
    normal_size: Option<egui::Vec2>,
    resize_increments: Option<egui::Vec2>,
    pbuffer: Option<glutin::surface::Surface<glutin::surface::PbufferSurface>>,
}

impl WaylandRoot {
    fn take_visibility_commands(&mut self, commands: &mut Vec<egui::ViewportCommand>) {
        commands.retain(|command| {
            if let egui::ViewportCommand::Visible(visible) = command {
                self.requested_visibility = Some(*visible);
                false
            } else {
                true
            }
        });
    }

    fn take_transition(&mut self) -> Option<RootAttachment> {
        let requested = match self.requested_visibility.take()? {
            true => RootAttachment::Attached,
            false => RootAttachment::Detached,
        };
        (requested != self.attachment).then_some(requested)
    }
}

fn matches_current_window(id: WindowId, current: Option<WindowId>) -> bool {
    current == Some(id)
}

fn root_close_result(detached: bool, closing: bool) -> EventResult {
    match (detached, closing) {
        (_, false) => EventResult::Wait,
        (false, true) => EventResult::CloseRequested,
        (true, true) => EventResult::CloseAndExit,
    }
}

struct Viewport {
    ids: ViewportIdPair,
    class: ViewportClass,
    builder: ViewportBuilder,
    deferred_commands: Vec<egui::viewport::ViewportCommand>,
    info: ViewportInfo,
    actions_requested: Vec<egui_winit::ActionRequested>,

    /// Any not yet applied deltas for this viewport.
    pending_delta: TexturesDelta,

    /// The user-callback that shows the ui.
    /// None for immediate viewports.
    viewport_ui_cb: Option<Arc<DeferredViewportUiCallback>>,

    // These three live and die together.
    // TODO(emilk): clump them together into one struct!
    gl_surface: Option<glutin::surface::Surface<glutin::surface::WindowSurface>>,
    window: Option<Arc<Window>>,
    egui_winit: Option<egui_winit::State>,
}

impl Viewport {
    /// Forward raw mouse motion to egui.
    ///
    /// Returns the window to repaint if the event was used.
    fn on_mouse_motion(&mut self, delta: (f64, f64)) -> Option<winit::window::WindowId> {
        let window = self.window.as_ref()?;
        let egui_winit = self.egui_winit.as_mut()?;
        egui_winit.on_mouse_motion(delta).then(|| window.id())
    }

    /// Apply the commands, or defer them until we have a window.
    fn process_commands(
        &mut self,
        egui_ctx: &egui::Context,
        mut commands: Vec<egui::ViewportCommand>,
    ) {
        self.deferred_commands.append(&mut commands);

        if let Some(window) = &self.window {
            let started_wm_drag = self.deferred_commands.iter().any(|cmd| {
                matches!(
                    cmd,
                    egui::ViewportCommand::StartDrag | egui::ViewportCommand::BeginResize(_)
                )
            });
            egui_winit::process_viewport_commands(
                egui_ctx,
                &mut self.info,
                core::mem::take(&mut self.deferred_commands),
                window,
                &mut self.actions_requested,
            );
            if started_wm_drag && let Some(egui_winit) = &mut self.egui_winit {
                super::winit_integration::release_primary_after_wm_drag(
                    egui_ctx,
                    egui_winit,
                    self.ids.this,
                );
            }
        }
    }
}

impl Drop for Viewport {
    fn drop(&mut self) {
        // Avoid debug panic when dropping unapplied deltas on teardown
        self.pending_delta.clear();
    }
}

// ----------------------------------------------------------------------------

fn create_window_for_viewport(
    egui_ctx: &egui::Context,
    gl_config: &glutin::config::Config,
    builder: &ViewportBuilder,
    event_loop: &ActiveEventLoop,
    activation_token: Option<String>,
) -> Result<(Arc<Window>, ViewportInfo)> {
    let window_attributes = egui_winit::apply_monitor_to_window_attributes(
        egui_winit::create_winit_window_attributes(egui_ctx, builder.clone()),
        builder,
        event_loop,
    );
    #[cfg(all(feature = "wayland", target_os = "linux"))]
    let window_attributes = {
        use winit::platform::startup_notify::WindowAttributesExtStartupNotify as _;
        if let Some(token) = activation_token {
            window_attributes.with_activation_token(winit::window::ActivationToken::from_raw(token))
        } else {
            window_attributes
        }
    };
    #[cfg(not(all(feature = "wayland", target_os = "linux")))]
    let _ = activation_token;
    if window_attributes.transparent()
        && gl_config.supports_transparency() == Some(false)
        && !cfg!(target_os = "windows")
    {
        log::error!("Cannot create transparent window: the GL config does not support it");
    }

    let window = cfg_select! {
        target_os = "windows" => {
            if window_attributes.transparent() {
                // Preserve explicitly requested transparency for both root and child windows.
                // Some GL paths report no transparency support although composition works.
                event_loop.create_window(window_attributes)?
            } else {
                glutin_winit::finalize_window(event_loop, window_attributes, gl_config)?
            }
        }
        _ => {
            // Keep the normal platform-specific finalization path elsewhere.
            glutin_winit::finalize_window(event_loop, window_attributes, gl_config)?
        }
    };
    egui_winit::apply_viewport_builder_to_window(egui_ctx, &window, builder);

    let mut viewport_info = ViewportInfo::default();
    egui_winit::update_viewport_info(&mut viewport_info, egui_ctx, &window, true);
    Ok((Arc::new(window), viewport_info))
}

// ----------------------------------------------------------------------------

impl<'app> GlowWinitApp<'app> {
    pub fn new(
        event_loop: &EventLoop<UserEvent>,
        app_name: &str,
        native_options: NativeOptions,
        egui_ctx: Option<egui::Context>,
        app_creator: AppCreator<'app>,
    ) -> Self {
        profiling::function_scope!();
        Self {
            repaint_proxy: Arc::new(egui::mutex::Mutex::new(event_loop.create_proxy())),
            app_name: app_name.to_owned(),
            native_options,
            running: None,
            app_creator: Some(app_creator),
            egui_ctx,
        }
    }

    #[expect(unsafe_code)]
    fn create_glutin_windowed_context(
        egui_ctx: &egui::Context,
        event_loop: &ActiveEventLoop,
        storage: Option<&dyn Storage>,
        native_options: &mut NativeOptions,
    ) -> Result<(GlutinWindowContext, egui_glow::Painter)> {
        profiling::function_scope!();
        let mut window_settings = epi_integration::load_window_settings(storage);

        let winit_window_builder = epi_integration::viewport_builder(
            egui_ctx.zoom_factor(),
            event_loop,
            native_options,
            &mut window_settings,
        )
        .with_visible(false); // Start hidden until we render the first frame to fix white flash on startup (https://github.com/emilk/egui/pull/3631)

        let mut glutin_window_context = unsafe {
            GlutinWindowContext::new(egui_ctx, winit_window_builder, native_options, event_loop)?
        };

        // Creates the window - must come before we create our glow context
        glutin_window_context.initialize_window(ViewportId::ROOT, event_loop)?;

        {
            let viewport = &glutin_window_context.viewports[&ViewportId::ROOT];
            let window = viewport.window.as_ref().unwrap(); // Can't fail - we just called `initialize_all_viewports`
            epi_integration::apply_window_settings(window, window_settings);
        }

        let gl = unsafe {
            profiling::scope!("glow::Context::from_loader_function");
            Arc::new(glow::Context::from_loader_function(|s| {
                let s = std::ffi::CString::new(s)
                    .expect("failed to construct C string from string for gl proc address");

                glutin_window_context.get_proc_address(&s)
            }))
        };

        let painter = egui_glow::Painter::new(
            gl,
            "",
            native_options.glow_options.shader_version,
            native_options.dithering,
        )?;

        Ok((glutin_window_context, painter))
    }

    fn init_run_state(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) -> Result<&mut GlowWinitRunning<'app>> {
        profiling::function_scope!();

        let storage = if let Some(file) = &self.native_options.persistence_path {
            epi_integration::create_storage_with_file(file)
        } else {
            epi_integration::create_storage(
                self.native_options
                    .viewport
                    .app_id
                    .as_ref()
                    .unwrap_or(&self.app_name),
            )
        };

        let egui_ctx = self
            .egui_ctx
            .take()
            .unwrap_or_else(|| create_egui_context(storage.as_deref()));

        let (mut glutin, painter) = Self::create_glutin_windowed_context(
            &egui_ctx,
            event_loop,
            storage.as_deref(),
            &mut self.native_options,
        )?;
        let gl = Arc::clone(painter.gl());

        let max_texture_side = painter.max_texture_side();
        glutin.max_texture_side = Some(max_texture_side);
        for viewport in glutin.viewports.values_mut() {
            if let Some(egui_winit) = viewport.egui_winit.as_mut() {
                egui_winit.set_max_texture_side(max_texture_side);
            }
        }

        let painter = Rc::new(RefCell::new(painter));

        let integration = EpiIntegration::new(
            egui_ctx,
            &glutin.window(ViewportId::ROOT),
            &self.app_name,
            &self.native_options,
            storage,
            Some(Arc::clone(&gl)),
            Some(Box::new({
                let painter = Rc::clone(&painter);
                move |native| painter.borrow_mut().register_native_texture(native)
            })),
            #[cfg(feature = "wgpu_no_default_features")]
            None,
        );

        {
            let event_loop_proxy = Arc::clone(&self.repaint_proxy);
            integration
                .egui_ctx
                .set_request_repaint_callback(move |info| {
                    log::trace!("request_repaint_callback: {info:?}");
                    let when = Instant::now() + info.delay;
                    let cumulative_pass_nr = info.current_cumulative_pass_nr;
                    event_loop_proxy
                        .lock()
                        .send_event(UserEvent::RequestRepaint {
                            viewport_id: info.viewport_id,
                            when,
                            cumulative_pass_nr,
                        })
                        .ok();
                });
        }

        #[cfg(feature = "accesskit")]
        {
            let event_loop_proxy = self.repaint_proxy.lock().clone();
            let viewport = glutin.viewports.get_mut(&ViewportId::ROOT).unwrap(); // we always have a root
            if let Viewport {
                window: Some(window),
                egui_winit: Some(egui_winit),
                ..
            } = viewport
            {
                egui_winit.init_accesskit(event_loop, window, event_loop_proxy);
            }
        }

        if self
            .native_options
            .viewport
            .mouse_passthrough
            .unwrap_or(false)
            && let Err(err) = glutin.window(ViewportId::ROOT).set_cursor_hittest(false)
        {
            log::warn!("set_cursor_hittest(false) failed: {err}");
        }

        let app_creator = core::mem::take(&mut self.app_creator)
            .expect("Single-use AppCreator has unexpectedly already been taken");

        crate::maybe_attach_inspection_plugin(&integration.egui_ctx, Some(self.app_name.clone()));

        let app: Box<dyn 'app + App> = {
            // Use latest raw_window_handle for eframe compatibility
            use raw_window_handle::{HasDisplayHandle as _, HasWindowHandle as _};

            let gl_config = glutin.gl_config.clone();
            let get_proc_address = move |addr: &_| gl_config.display().get_proc_address(addr);
            let window = glutin.window(ViewportId::ROOT);
            let cc = CreationContext {
                egui_ctx: integration.egui_ctx.clone(),
                integration_info: integration.frame.info().clone(),
                storage: integration.frame.storage(),
                gl: Some(gl),
                get_proc_address: Some(Arc::new(get_proc_address)),
                #[cfg(feature = "wgpu_no_default_features")]
                wgpu_render_state: None,
                window: Some(Arc::clone(&window)),
                raw_display_handle: window.display_handle().map(|h| h.as_raw()),
                raw_window_handle: window.window_handle().map(|h| h.as_raw()),
            };
            profiling::scope!("app_creator");
            app_creator(&cc).map_err(crate::Error::AppCreation)?
        };

        let glutin = Rc::new(RefCell::new(glutin));

        {
            // Create weak pointers so that we don't keep
            // state alive for too long.
            let glutin = Rc::downgrade(&glutin);
            let painter = Rc::downgrade(&painter);
            let beginning = integration.beginning;

            egui::Context::set_immediate_viewport_renderer(move |egui_ctx, immediate_viewport| {
                if let (Some(glutin), Some(painter)) = (glutin.upgrade(), painter.upgrade()) {
                    render_immediate_viewport(
                        egui_ctx,
                        &glutin,
                        &painter,
                        beginning,
                        immediate_viewport,
                    );
                } else {
                    log::warn!("render_sync_callback called after window closed");
                }
            });
        }

        #[cfg(feature = "accesskit")]
        let accesskit_proxy = self.repaint_proxy.lock().clone();

        Ok(self.running.insert(GlowWinitRunning {
            integration,
            app,
            glutin,
            painter,
            pending_deltas: Default::default(),
            #[cfg(feature = "accesskit")]
            accesskit_proxy,
        }))
    }
}

impl WinitApp for GlowWinitApp<'_> {
    fn egui_ctx(&self) -> Option<&egui::Context> {
        self.running.as_ref().map(|r| &r.integration.egui_ctx)
    }

    fn window(&self, window_id: WindowId) -> Option<Arc<Window>> {
        let running = self.running.as_ref()?;
        let glutin = running.glutin.borrow();
        let viewport_id = glutin.active_viewport_id(window_id)?;
        if let Some(viewport) = glutin.viewports.get(&viewport_id) {
            viewport.window.clone()
        } else {
            None
        }
    }

    fn window_id_from_viewport_id(&self, id: ViewportId) -> Option<WindowId> {
        self.running
            .as_ref()?
            .glutin
            .borrow()
            .window_from_viewport
            .get(&id)
            .copied()
    }

    fn is_detached(&self, id: ViewportId) -> bool {
        id == ViewportId::ROOT
            && self
                .running
                .as_ref()
                .is_some_and(|running| running.glutin.borrow().root_detached())
    }

    fn run_detached(
        &mut self,
        event_loop: &ActiveEventLoop,
        id: ViewportId,
    ) -> Result<EventResult> {
        if !self.is_detached(id) {
            return Ok(EventResult::Wait);
        }
        let running = self.running.as_mut().unwrap();
        running.run_viewport(event_loop, id, PassMode::Full)
    }

    fn save(&mut self) {
        log::debug!("WinitApp::save called");
        if let Some(running) = self.running.as_mut() {
            profiling::function_scope!();

            // This is used because of the "save on suspend" logic on Android. Once the application is suspended, there is no window associated to it, which was causing panics when `.window().expect()` was used.
            let window_opt = running.glutin.borrow().window_opt(ViewportId::ROOT);

            running
                .integration
                .save(running.app.as_mut(), window_opt.as_deref());
        }
    }

    fn save_and_destroy(&mut self) {
        if let Some(mut running) = self.running.take() {
            profiling::function_scope!();

            let (window, context_bound) = {
                let mut glutin = running.glutin.borrow_mut();
                let context_bound = !glutin.root_detached() || glutin.bind_detached_context();
                (glutin.window_opt(ViewportId::ROOT), context_bound)
            };
            running.integration.egui_ctx.on_exit();
            running
                .integration
                .save(running.app.as_mut(), window.as_deref());
            if context_bound {
                running.app.on_exit(Some(running.painter.borrow().gl()));
                running.painter.borrow_mut().destroy();
            } else {
                log::error!("Unable to bind the detached Wayland GL context for shutdown");
                running.app.on_exit(None);
            }
        }
    }

    fn run_ui_and_paint(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        mode: PassMode,
    ) -> Result<EventResult> {
        if let Some(running) = &mut self.running {
            running.run_ui_and_paint(event_loop, window_id, mode)
        } else {
            Ok(EventResult::Wait)
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) -> crate::Result<EventResult> {
        log::debug!("Event::Resumed");

        let running = if let Some(running) = &mut self.running {
            // Not the first resume event. Create all outstanding windows.
            running
                .glutin
                .borrow_mut()
                .initialize_all_windows(event_loop);
            running
        } else {
            // First resume event. Create our root window etc.
            self.init_run_state(event_loop)?
        };
        let glutin = running.glutin.borrow();
        Ok(if glutin.root_detached() {
            EventResult::RepaintDetachedRoot(Instant::now())
        } else {
            EventResult::RepaintNow(glutin.window_from_viewport[&ViewportId::ROOT])
        })
    }

    fn suspended(&mut self, _: &ActiveEventLoop) -> crate::Result<EventResult> {
        if let Some(running) = &mut self.running {
            running.glutin.borrow_mut().on_suspend()?;
        }
        Ok(EventResult::Save)
    }

    fn device_event(
        &mut self,
        _: &ActiveEventLoop,
        _: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) -> crate::Result<EventResult> {
        if let winit::event::DeviceEvent::MouseMotion { delta } = event
            && let Some(running) = &mut self.running
        {
            // `MouseMotion` is not associated with any window, so we deliver it to
            // the viewport that has the pointer (or an ongoing drag), preferring the focused one.
            // We don't require that viewport to have focus, since another viewport may have stolen it
            // (e.g. on Wayland, where focus-stealing prevention can refuse `ViewportCommand::Focus`).
            let mut glutin = running.glutin.borrow_mut();
            let focused_viewport = glutin.focused_viewport;
            let viewports = &mut glutin.viewports;
            if let Some(window_id) = focused_viewport
                .and_then(|id| viewports.get_mut(&id))
                .and_then(|viewport| viewport.on_mouse_motion(delta))
                .or_else(|| {
                    viewports
                        .values_mut()
                        .find_map(|viewport| viewport.on_mouse_motion(delta))
                })
            {
                return Ok(EventResult::RepaintNext(window_id));
            }
        }

        Ok(EventResult::Wait)
    }

    fn window_event(
        &mut self,
        _: &ActiveEventLoop,
        window_id: WindowId,
        event: winit::event::WindowEvent,
    ) -> Result<EventResult> {
        if let Some(running) = &mut self.running {
            Ok(running.on_window_event(window_id, &event))
        } else {
            Ok(EventResult::Exit)
        }
    }

    #[cfg(feature = "accesskit")]
    fn on_accesskit_event(&mut self, event: accesskit_winit::Event) -> crate::Result<EventResult> {
        use super::winit_integration;

        if let Some(running) = &self.running {
            let mut glutin = running.glutin.borrow_mut();
            if let Some(viewport_id) = glutin.active_viewport_id(event.window_id)
                && let Some(viewport) = glutin.viewports.get_mut(&viewport_id)
                && let Some(egui_winit) = &mut viewport.egui_winit
            {
                return Ok(winit_integration::on_accesskit_window_event(
                    egui_winit,
                    event.window_id,
                    &event.window_event,
                ));
            }
        }

        Ok(EventResult::Wait)
    }
}

impl GlowWinitRunning<'_> {
    fn run_ui_and_paint(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        mode: PassMode,
    ) -> Result<EventResult> {
        profiling::function_scope!();

        let Some(viewport_id) = self.glutin.borrow().active_viewport_id(window_id) else {
            return Ok(EventResult::Wait);
        };

        self.run_viewport(event_loop, viewport_id, mode)
    }

    fn run_viewport(
        &mut self,
        event_loop: &ActiveEventLoop,
        viewport_id: ViewportId,
        mode: PassMode,
    ) -> Result<EventResult> {
        profiling::finish_frame!();

        let mut frame_timer = crate::stopwatch::Stopwatch::new();
        frame_timer.start();

        {
            let glutin = self.glutin.borrow();
            let viewport = &glutin.viewports[&viewport_id];
            let is_immediate = viewport.viewport_ui_cb.is_none();
            if is_immediate && viewport_id != ViewportId::ROOT {
                // This will only happen if this is an immediate viewport.
                // That means that the viewport cannot be rendered by itself and needs his parent to be rendered.
                if let Some(parent_viewport) = glutin.viewports.get(&viewport.ids.parent)
                    && let Some(window) = parent_viewport.window.as_ref()
                {
                    return Ok(EventResult::RepaintNext(window.id()));
                }
                if viewport.ids.parent == ViewportId::ROOT && glutin.root_detached() {
                    return Ok(EventResult::RepaintDetachedRoot(Instant::now()));
                }
                return Ok(EventResult::Wait);
            }
        }

        let detached = viewport_id == ViewportId::ROOT && self.glutin.borrow().root_detached();
        let (raw_input, viewport_ui_cb, is_visible, show_ui) = if detached {
            let mut glutin = self.glutin.borrow_mut();
            if !glutin.bind_detached_context() {
                // Keep servicing the tray so the user can attempt a remap.
                log::warn!("Unable to make the detached Wayland GL context current");
            }
            let info = &glutin.viewports[&ViewportId::ROOT].info;
            let raw_input = egui::RawInput {
                screen_rect: info
                    .inner_rect
                    .map(|rect| egui::Rect::from_min_size(egui::Pos2::ZERO, rect.size())),
                focused: false,
                ..Default::default()
            };
            (raw_input, None, false, true)
        } else {
            let mut glutin = self.glutin.borrow_mut();
            let egui_ctx = glutin.egui_ctx.clone();
            if viewport_id == ViewportId::ROOT {
                glutin.remember_normal_root_size();
            }
            let Some(viewport) = glutin.viewports.get_mut(&viewport_id) else {
                return Ok(EventResult::Wait);
            };
            let Some(window) = viewport.window.as_ref() else {
                return Ok(EventResult::Wait);
            };
            egui_winit::update_viewport_info(&mut viewport.info, &egui_ctx, window, false);

            let has_paint_while_hidden = viewport
                .actions_requested
                .iter()
                .any(|action| matches!(action, egui_winit::ActionRequested::PaintWhileHidden));
            let logic_only_root_ui = mode == PassMode::LogicOnly
                && viewport_id == egui::ViewportId::ROOT
                && has_paint_while_hidden;
            let wants_paint = viewport
                .actions_requested
                .iter()
                .any(egui_winit::ActionRequested::wants_paint);
            let has_screenshot = viewport
                .actions_requested
                .iter()
                .any(|action| matches!(action, egui_winit::ActionRequested::Screenshot(_)));
            // A hidden window is not painted, since nothing would be shown — unless someone
            // wants the pixels anyway, e.g. to screenshot an app that is in the background.
            // The root window is created hidden (`with_visible(false)`) and revealed in
            // `EpiIntegration::post_rendering` after frame 1 paints, so allow the first
            // ROOT frame to bypass `is_invisible_or_minimized(window)`.
            // A LogicOnly pass on ROOT with PaintWhileHidden runs UI/viewport declarations
            // for child viewports (such as the fallback overlay) without clearing or
            // swapping ROOT's occluded surface.
            let is_visible = should_paint_viewport(ViewportPaintCheck {
                mode,
                viewport_id,
                is_first_frame: self.integration.is_first_frame(),
                window_invisible_or_minimized: is_invisible_or_minimized(window),
                viewport_info_visible: viewport.info.visible(),
                wants_paint,
                has_screenshot,
                logic_only_root_ui,
            });

            let Some(egui_winit) = viewport.egui_winit.as_mut() else {
                return Ok(EventResult::Wait);
            };
            // An overdue redraw can trigger a logic-only tick while the
            // compositor still owes us a real frame. Deferred children (e.g.
            // overlay Notes) have no logic callback to consume their input.
            // Leave their events queued until the UI actually runs.
            let viewport_ui_cb = viewport.viewport_ui_cb.clone();
            let raw_input = if mode == PassMode::LogicOnly
                && viewport_ui_cb.is_some()
                && !wants_paint
                && !is_visible
            {
                egui::RawInput::default()
            } else {
                egui_winit.take_egui_input(window)
            };

            // If the root viewport isn't visible (or its Wayland frame callback was withheld
            // while covered by a maximized child window like Friends & Chat), still run the
            // full UI pass whenever a child immediate viewport is visible so that child
            // window keeps painting.
            if wants_paint && !is_visible {
                // Run the root UI to manage child windows without presenting
                // a buffer for a minimized or tray-hidden window.
                viewport.actions_requested.retain(|action| {
                    !matches!(action, egui_winit::ActionRequested::PaintWhileHidden)
                });
            }
            let has_visible_descendant = glutin.viewports.values().any(|child| {
                child.ids.parent == viewport_id
                    && child.ids.this != viewport_id
                    && child.viewport_ui_cb.is_none()
                    && is_viewport_or_descendant_visible(&glutin.viewports, child.ids.this)
            });
            let show_ui = is_visible || has_visible_descendant || wants_paint || logic_only_root_ui;

            (raw_input, viewport_ui_cb, is_visible, show_ui)
        };
        let mut raw_input = raw_input;
        self.integration.pre_update();
        raw_input.viewports = self
            .glutin
            .borrow()
            .viewports
            .iter()
            .map(|(id, viewport)| (*id, viewport.info.clone()))
            .collect();

        if !show_ui {
            // Nothing will be shown, so we run no egui pass at all.
            // That way all ui state is left untouched, and is still there
            // when this viewport becomes visible again.
            let is_root_viewport = viewport_ui_cb.is_none();
            if is_root_viewport {
                // The app logic keeps ticking, so it can e.g. ask to be shown again:
                let egui::LogicOutput {
                    platform_output,
                    viewport_commands,
                } = self
                    .integration
                    .update_logic_only(self.app.as_mut(), raw_input);

                let mut glutin = self.glutin.borrow_mut();
                if let Some(viewport) = glutin.viewports.get_mut(&viewport_id) {
                    viewport.info.events.clear(); // they should have been processed
                    if let Some(window) = viewport.window.clone()
                        && let Some(egui_winit) = viewport.egui_winit.as_mut()
                    {
                        egui_winit.handle_platform_output_with_event_loop(
                            &window,
                            event_loop,
                            platform_output,
                        );
                    }
                }
                for (id, commands) in viewport_commands {
                    glutin.process_commands(id, &self.integration.egui_ctx, commands);
                }
            }

            sleep_if_invisible_or_minimized(
                self.glutin
                    .borrow()
                    .viewports
                    .get(&viewport_id)
                    .and_then(|viewport| viewport.window.as_deref()),
            );

            return Ok(self.finish_root_transition(event_loop));
        }

        // HACK: In order to get the right clear_color, the system theme needs to be set, which
        // usually only happens in the `update` call. So we call Options::begin_pass early
        // to set the right theme. Without this there would be a black flash on the first frame.
        self.integration
            .egui_ctx
            .options_mut(|opt| opt.begin_pass(&raw_input));
        let clear_color = if is_visible {
            self.app
                .clear_color(&self.integration.egui_ctx.global_style().visuals)
        } else {
            [0.0; 4]
        };

        let has_many_viewports = self.glutin.borrow().viewports.len() > 1;
        let clear_before_update = !has_many_viewports; // HACK: for some reason, an early clear doesn't "take" on Mac with multiple viewports.

        if is_visible && clear_before_update {
            // clear before we call update, so users can paint between clear-color and egui windows:

            let mut glutin = self.glutin.borrow_mut();
            let GlutinWindowContext {
                viewports,
                current_gl_context,
                not_current_gl_context,
                current_viewport,
                ..
            } = &mut *glutin;
            let viewport = &viewports[&viewport_id];
            let Some(window) = viewport.window.as_ref() else {
                return Ok(EventResult::Wait);
            };
            let Some(gl_surface) = viewport.gl_surface.as_ref() else {
                return Ok(EventResult::Wait);
            };

            let screen_size_in_pixels: [u32; 2] = window.inner_size().into();

            {
                frame_timer.pause();
                change_gl_context(
                    current_gl_context,
                    not_current_gl_context,
                    current_viewport,
                    viewport_id,
                    gl_surface,
                );
                frame_timer.resume();
            }

            self.painter
                .borrow()
                .clear(screen_size_in_pixels, clear_color);
        }

        // ------------------------------------------------------------
        // The update function, which could call immediate viewports,
        // so make sure we don't hold any locks here required by the immediate viewports rendeer.

        let full_output =
            self.integration
                .update(self.app.as_mut(), viewport_ui_cb.as_deref(), raw_input);

        // ------------------------------------------------------------

        let Self {
            integration,
            app,
            glutin,
            painter,
            pending_deltas,
            ..
        } = self;

        let mut glutin = glutin.borrow_mut();
        let mut painter = painter.borrow_mut();

        let egui::FullOutput {
            platform_output,
            textures_delta,
            shapes,
            pixels_per_point,
            viewport_output,
        } = full_output;
        pending_deltas.append(textures_delta);

        glutin.remove_viewports_not_in(&viewport_output);

        let GlutinWindowContext {
            viewports,
            current_gl_context,
            not_current_gl_context,
            current_viewport,
            ..
        } = &mut *glutin;

        let Some(viewport) = viewports.get_mut(&viewport_id) else {
            return Ok(EventResult::Wait);
        };

        viewport.info.events.clear(); // they should have been processed
        let window = viewport.window.clone();
        if let (Some(window), Some(egui_winit)) = (&window, &mut viewport.egui_winit) {
            egui_winit.handle_platform_output_with_event_loop(window, event_loop, platform_output);
        }

        if !is_visible {
            viewport
                .actions_requested
                .retain(|action| !matches!(action, egui_winit::ActionRequested::PaintWhileHidden));
        }

        if is_visible {
            let window = window.as_ref().unwrap();
            let gl_surface = viewport.gl_surface.as_ref().unwrap();
            let egui_winit = viewport.egui_winit.as_mut().unwrap();
            let clipped_primitives = integration.egui_ctx.tessellate(shapes, pixels_per_point);

            {
                // We may need to switch contexts again, because of immediate viewports:
                frame_timer.pause();
                change_gl_context(
                    current_gl_context,
                    not_current_gl_context,
                    current_viewport,
                    viewport_id,
                    gl_surface,
                );
                frame_timer.resume();
            }

            let screen_size_in_pixels: [u32; 2] = window.inner_size().into();

            if !clear_before_update {
                painter.clear(screen_size_in_pixels, clear_color);
            }

            painter.paint_and_update_textures(
                screen_size_in_pixels,
                pixels_per_point,
                &clipped_primitives,
                pending_deltas,
            );

            {
                let mut screenshot_callbacks = Vec::new();
                for action in viewport.actions_requested.drain(..) {
                    match action {
                        ActionRequested::Screenshot(callback) => {
                            screenshot_callbacks.push(callback);
                        }
                        ActionRequested::PaintWhileHidden => {
                            // Painting this frame is all it asked for.
                        }
                        ActionRequested::Cut => {
                            egui_winit.egui_input_mut().events.push(egui::Event::Cut);
                        }
                        ActionRequested::Copy => {
                            egui_winit.egui_input_mut().events.push(egui::Event::Copy);
                        }
                        ActionRequested::Paste => {
                            if let Some(contents) = egui_winit.clipboard_text() {
                                let contents = contents.replace("\r\n", "\n");
                                if !contents.is_empty() {
                                    egui_winit
                                        .egui_input_mut()
                                        .events
                                        .push(egui::Event::Paste(contents));
                                }
                            } else if let Some(image) = egui_winit.clipboard_image() {
                                egui_winit
                                    .egui_input_mut()
                                    .events
                                    .push(egui::Event::PasteImage(std::sync::Arc::new(image)));
                            }
                        }
                    }
                }

                if !screenshot_callbacks.is_empty() {
                    let screenshot = Arc::new(painter.read_screen_rgba(screen_size_in_pixels));
                    for callback in screenshot_callbacks {
                        callback.complete(Arc::clone(&screenshot));
                    }
                }

                if viewport_id == ViewportId::ROOT {
                    integration.post_rendering(window);
                }
            }

            let mut recreate_surface = false;
            {
                // vsync - don't count as frame-time:
                frame_timer.pause();
                profiling::scope!("swap_buffers");
                let context = current_gl_context.as_ref().ok_or_else(|| {
                    egui_glow::PainterError::from(
                        "failed to get current context to swap buffers".to_owned(),
                    )
                })?;

                // On Wayland this makes winit hold back the next `RedrawRequested` until the
                // compositor sends a frame callback. That is our frame pacing there, since we
                // swap with interval 0 on Wayland (see `GlutinWindowContext::new`).
                // egui-wgpu does the same. A no-op on other platforms.
                window.pre_present_notify();
                if let Err(err) = gl_surface.swap_buffers(context) {
                    if err.error_kind() == glutin::error::ErrorKind::BadSurface {
                        log::warn!(
                            "swap_buffers returned BadSurface for viewport {viewport_id:?}; recreating surface: {err}"
                        );
                        recreate_surface = true;
                    } else {
                        return Err(err.into());
                    }
                }
                frame_timer.resume();
            }

            if recreate_surface {
                glutin.unbind_surface_before_drop(viewport_id, Some(&viewport_output));
                if let Some(viewport) = glutin.viewports.get_mut(&viewport_id) {
                    viewport.gl_surface = None;
                }
                if viewport_output.contains_key(&viewport_id) {
                    integration.egui_ctx.request_repaint_of(viewport_id);
                }
            }

            // give it time to settle:
            #[cfg(feature = "__screenshot")]
            if integration.egui_ctx.cumulative_pass_nr() == 2
                && let Ok(path) = std::env::var("EFRAME_SCREENSHOT_TO")
            {
                save_screenshot_and_exit(&path, &painter, screen_size_in_pixels);
            }
        }

        if detached && !pending_deltas.is_empty() && glutin.bind_detached_context() {
            apply_texture_deltas(&mut painter, pending_deltas);
        }

        glutin.handle_viewport_output(event_loop, &integration.egui_ctx, viewport_output);
        let textures_applied = pending_deltas.is_empty();

        integration.report_frame_time(frame_timer.total_time_sec()); // don't count auto-save time as part of regular frame time

        integration.maybe_autosave(
            app.as_mut(),
            window
                .as_deref()
                .filter(|_| viewport_id == ViewportId::ROOT),
        );

        if let Some(window) = &window {
            sleep_if_invisible_or_minimized(Some(window));
        }
        drop(window);
        drop(painter);
        drop(glutin);

        let result = self.finish_root_transition(event_loop);
        if textures_applied {
            self.app
                .post_frame(&self.integration.egui_ctx, &mut self.integration.frame);
        }
        Ok(result)
    }

    fn finish_root_transition(&mut self, event_loop: &ActiveEventLoop) -> EventResult {
        let mut glutin = self.glutin.borrow_mut();
        let detached = glutin.root_detached();
        if self.integration.should_close() {
            return root_close_result(detached, true);
        }

        let token = self.integration.frame.window_activation_token.take();
        let Some(transition) = glutin
            .wayland_root
            .as_mut()
            .and_then(WaylandRoot::take_transition)
        else {
            return EventResult::Wait;
        };

        match transition {
            RootAttachment::Detached => {
                if !glutin.bind_offscreen_context() {
                    log::warn!(
                        "No offscreen Wayland EGL binding is available. Minimizing the root window."
                    );
                    glutin.process_commands(
                        ViewportId::ROOT,
                        &self.integration.egui_ctx,
                        vec![egui::ViewportCommand::Minimized(true)],
                    );
                    return EventResult::Wait;
                }

                let window = glutin.window(ViewportId::ROOT);
                glutin.remember_normal_root_size();
                drop(glutin);
                self.integration.save(self.app.as_mut(), Some(&window));
                let id = window.id();
                drop(window);

                self.integration.set_root_window(None);
                self.glutin.borrow_mut().detach_root(id);
                EventResult::RootDetached(id)
            }
            RootAttachment::Attached => match glutin.reattach_root(event_loop, token) {
                Ok((window, state)) => {
                    #[cfg(feature = "accesskit")]
                    let state = {
                        let mut state = state;
                        state.init_accesskit(event_loop, &window, self.accesskit_proxy.clone());
                        state
                    };
                    let id = window.id();
                    glutin
                        .viewports
                        .get_mut(&ViewportId::ROOT)
                        .unwrap()
                        .egui_winit = Some(state);
                    self.integration.set_root_window(Some(window));
                    glutin.process_commands(
                        ViewportId::ROOT,
                        &self.integration.egui_ctx,
                        Vec::new(),
                    );
                    self.integration
                        .egui_ctx
                        .request_repaint_of(ViewportId::ROOT);
                    EventResult::RepaintNext(id)
                }
                Err(err) => {
                    log::warn!("Unable to restore the Wayland root window: {err}");
                    EventResult::Wait
                }
            },
        }
    }

    fn on_window_event(
        &mut self,
        window_id: WindowId,
        event: &winit::event::WindowEvent,
    ) -> EventResult {
        let mut glutin = self.glutin.borrow_mut();
        let Some(viewport_id) = glutin.active_viewport_id(window_id) else {
            return EventResult::Wait;
        };
        let viewport_id = Some(viewport_id);

        // On Windows, if a window is resized by the user, it should repaint synchronously, inside the
        // event handler.
        //
        // If this is not done, the compositor will assume that the window does not want to redraw,
        // and continue ahead.
        //
        // In eframe's case, that causes the window to rapidly flicker, as it struggles to deliver
        // new frames to the compositor in time.
        //
        // The flickering is technically glutin or glow's fault, but we should be responding properly
        // to resizes anyway, as doing so avoids dropping frames.
        //
        // See: https://github.com/emilk/egui/issues/903
        let mut repaint_asap = false;
        let mut lost_focus = false;

        match event {
            winit::event::WindowEvent::Focused(focused) => {
                let focused = if cfg!(target_os = "macos")
                    && let Some(viewport_id) = viewport_id
                    && let Some(viewport) = glutin.viewports.get(&viewport_id)
                    && let Some(window) = &viewport.window
                {
                    // TODO(emilk): remove this work-around once we update winit
                    // https://github.com/rust-windowing/winit/issues/4371
                    // https://github.com/emilk/egui/issues/7588
                    window.has_focus()
                } else {
                    *focused
                };

                lost_focus = !focused;
                glutin.focused_viewport = focused.then_some(viewport_id).flatten();
            }

            // The reply to `Frame::request_activation_token`. Hold it for the app
            // to take, and repaint: a token is short-lived and single-use, so an
            // idle app must not have to wait for an unrelated event to notice it.
            winit::event::WindowEvent::ActivationTokenDone { token, .. } => {
                self.integration.frame.activation_token = Some(token.clone().into_raw());
                if let Some(viewport_id) = viewport_id {
                    self.integration.egui_ctx.request_repaint_of(viewport_id);
                } else {
                    self.integration.egui_ctx.request_repaint();
                }
            }

            winit::event::WindowEvent::Resized(physical_size) => {
                // The event can be stale: winit buffers events emitted while we create and set up
                // the window (e.g. maximize it), so it can arrive after the window has changed size again.
                let physical_size = &viewport_id
                    .and_then(|id| glutin.viewports.get(&id))
                    .and_then(|viewport| viewport.window.as_ref())
                    .map_or(*physical_size, |window| window.inner_size());

                // Resize with 0 width and height is used by winit to signal a minimize event on Windows.
                // See: https://github.com/rust-windowing/winit/issues/208
                // This solves an issue where the app would panic when minimizing on Windows.
                if 0 < physical_size.width
                    && 0 < physical_size.height
                    && let Some(viewport_id) = viewport_id
                {
                    repaint_asap = true;
                    glutin.resize(viewport_id, *physical_size);
                }
            }

            winit::event::WindowEvent::Occluded(is_occluded) => {
                if let Some(viewport_id) = viewport_id
                    && let Some(viewport) = glutin.viewports.get_mut(&viewport_id)
                {
                    viewport.info.occluded = Some(*is_occluded);
                }
            }

            winit::event::WindowEvent::CloseRequested => {
                if viewport_id == Some(ViewportId::ROOT) && self.integration.should_close() {
                    log::debug!(
                        "Received WindowEvent::CloseRequested for main viewport - shutting down."
                    );
                    return EventResult::CloseRequested;
                }

                log::debug!("Received WindowEvent::CloseRequested for viewport {viewport_id:?}");

                if let Some(viewport_id) = viewport_id
                    && let Some(viewport) = glutin.viewports.get_mut(&viewport_id)
                {
                    // Tell viewport it should close:
                    viewport.info.events.push(egui::ViewportEvent::Close);

                    // We may need to repaint both us and our parent to close the window,
                    // and perhaps twice (once to notice the close-event, once again to enforce it).
                    // `request_repaint_of` does a double-repaint though:
                    self.integration.egui_ctx.request_repaint_of(viewport_id);
                    self.integration
                        .egui_ctx
                        .request_repaint_of(viewport.ids.parent);
                }
            }
            _ => {}
        }

        if self.integration.should_close() {
            return EventResult::CloseRequested;
        }

        let mut event_response = egui_winit::EventResponse {
            consumed: false,
            repaint: false,
        };
        if let Some(viewport_id) = viewport_id {
            if let Some(viewport) = glutin.viewports.get_mut(&viewport_id) {
                if let (Some(window), Some(egui_winit)) =
                    (&viewport.window, &mut viewport.egui_winit)
                {
                    event_response = self.integration.on_window_event(window, egui_winit, event);
                    if lost_focus {
                        super::winit_integration::release_stuck_pointer_buttons(
                            &self.integration.egui_ctx,
                            egui_winit,
                            viewport_id,
                        );
                    }
                }
            } else {
                log::trace!("Ignoring event: no viewport for {viewport_id:?}");
            }
        } else {
            log::trace!("Ignoring event: no viewport_id");
        }

        if event_response.repaint {
            if repaint_asap {
                EventResult::RepaintNow(window_id)
            } else {
                EventResult::RepaintNext(window_id)
            }
        } else {
            EventResult::Wait
        }
    }
}

fn apply_texture_deltas(painter: &mut egui_glow::Painter, deltas: &mut TexturesDelta) {
    #[expect(clippy::iter_over_hash_type)]
    for (id, images) in deltas.set.drain() {
        for image in images {
            painter.set_texture(id, &image);
        }
    }
    #[expect(clippy::iter_over_hash_type)]
    for id in deltas.free.drain() {
        painter.free_texture(id);
    }
}

fn change_gl_context(
    current_gl_context: &mut Option<glutin::context::PossiblyCurrentContext>,
    not_current_gl_context: &mut Option<glutin::context::NotCurrentContext>,
    current_viewport: &mut Option<ViewportId>,
    viewport_id: ViewportId,
    gl_surface: &glutin::surface::Surface<glutin::surface::WindowSurface>,
) {
    profiling::function_scope!();

    // Early-out to save a lot of time: switching context is expensive,
    // especially on Windows (https://github.com/emilk/egui/issues/4173).
    //
    // We cannot rely only on `gl_surface.is_current`, because on Windows it ignores the surface
    // and only checks if the context is current. With several viewports sharing one context
    // (or after the surface the context was current on has been dropped), it gives the wrong
    // answer: https://github.com/emilk/egui/issues/4289
    // So we keep track of which viewport the context is current on ourselves.
    if *current_viewport == Some(viewport_id)
        && let Some(current_gl_context) = current_gl_context
    {
        profiling::scope!("is_current");
        if gl_surface.is_current(current_gl_context) {
            return;
        }
    }

    let not_current = if let Some(not_current_context) = not_current_gl_context.take() {
        not_current_context
    } else {
        profiling::scope!("make_not_current");
        *current_viewport = None;
        current_gl_context
            .take()
            .unwrap()
            .make_not_current()
            .unwrap()
    };

    profiling::scope!("make_current");
    *current_gl_context = Some(not_current.make_current(gl_surface).unwrap());
    *current_viewport = Some(viewport_id);
}

impl GlutinWindowContext {
    #[expect(unsafe_code)]
    unsafe fn new(
        egui_ctx: &egui::Context,
        viewport_builder: ViewportBuilder,
        native_options: &NativeOptions,
        event_loop: &ActiveEventLoop,
    ) -> Result<Self> {
        profiling::function_scope!();

        // There is a lot of complexity with opengl creation,
        // so prefer extensive logging to get all the help we can to debug issues.

        use glutin::prelude::*;
        // convert native options to glutin options
        let hardware_acceleration = match native_options.glow_options.hardware_acceleration {
            egui_glow::HardwareAcceleration::Required => Some(true),
            egui_glow::HardwareAcceleration::Preferred => None,
            egui_glow::HardwareAcceleration::Off => Some(false),
        };
        // On Wayland, winit paces `RedrawRequested` by the compositor's frame callbacks
        // (see `pre_present_notify`), which is what vsync means there. A blocking swap would add
        // nothing but a way to hang: a compositor may never present a hidden window's buffer.
        // See <https://github.com/emilk/egui/issues/5136>.
        let is_wayland = {
            use raw_window_handle::{HasDisplayHandle as _, RawDisplayHandle};
            event_loop
                .display_handle()
                .is_ok_and(|handle| matches!(handle.as_raw(), RawDisplayHandle::Wayland(_)))
        };
        let swap_interval = if native_options.glow_options.vsync && !is_wayland {
            glutin::surface::SwapInterval::Wait(NonZeroU32::MIN)
        } else {
            glutin::surface::SwapInterval::DontWait
        };
        /*  opengl setup flow goes like this:
            1. we create a configuration for opengl "Display" / "Config" creation
            2. choose between special extensions like glx or egl or wgl and use them to create config/display
            3. opengl context configuration
            4. opengl context creation
        */
        // start building config for gl display
        let config_template_builder = glutin::config::ConfigTemplateBuilder::new()
            .prefer_hardware_accelerated(hardware_acceleration)
            .with_depth_size(native_options.depth_buffer)
            .with_stencil_size(native_options.stencil_buffer)
            .with_transparency(native_options.viewport.transparent.unwrap_or(false));
        // we don't know if multi sampling option is set. so, check if its more than 0.
        let config_template_builder = if native_options.multisampling > 0 {
            config_template_builder.with_multisampling(
                native_options
                    .multisampling
                    .try_into()
                    .expect("failed to fit multisamples option of native_options into u8"),
            )
        } else {
            config_template_builder
        };

        log::debug!("trying to create glutin Display with config: {config_template_builder:?}");

        // Create GL display. This may probably create a window too on most platforms. Definitely on `MS windows`. Never on Android.
        let attributes = egui_winit::apply_monitor_to_window_attributes(
            egui_winit::create_winit_window_attributes(egui_ctx, viewport_builder.clone()),
            &viewport_builder,
            event_loop,
        );
        #[cfg(windows)]
        let attributes = {
            // winit treats the title-bar and taskbar icons independently.
            // Set ICON_BIG too, before Explorer can pick the launching game's .lnk.
            use winit::platform::windows::WindowAttributesExtWindows;
            let taskbar_icon = attributes.window_icon.clone();
            attributes.with_taskbar_icon(taskbar_icon)
        };
        let display_builder = glutin_winit::DisplayBuilder::new()
            // we might want to expose this option to users in the future. maybe using an env var or using native_options.
            //
            // The justification for FallbackEgl over PreferEgl is at https://github.com/emilk/egui/pull/2526#issuecomment-1400229576 .
            .with_preference(glutin_winit::ApiPreference::FallbackEgl)
            .with_window_attributes(Some(attributes));

        let (window, gl_config) = {
            profiling::scope!("DisplayBuilder::build");

            display_builder
                .build(
                    event_loop,
                    config_template_builder.clone(),
                    |mut config_iterator| {
                        let first = config_iterator.next().expect(
                            "failed to find a matching configuration for creating glutin config",
                        );
                        let config = if is_wayland
                            && !first
                                .config_surface_types()
                                .contains(glutin::config::ConfigSurfaceTypes::PBUFFER)
                        {
                            // Prefer a config with an offscreen fallback without requiring it
                            // from drivers that only support surfaceless Wayland rendering.
                            config_iterator
                                .find(|config| {
                                    config
                                        .config_surface_types()
                                        .contains(glutin::config::ConfigSurfaceTypes::PBUFFER)
                                        && config.supports_transparency()
                                            == first.supports_transparency()
                                })
                                .unwrap_or(first)
                        } else {
                            first
                        };
                        log::debug!(
                            "using the first config from config picker closure. config: {config:?}"
                        );
                        config
                    },
                )
                .map_err(|e| crate::Error::NoGlutinConfigs(config_template_builder.build(), e))?
        };
        if let Some(window) = &window {
            egui_winit::apply_viewport_builder_to_window(egui_ctx, window, &viewport_builder);
        }

        let gl_display = gl_config.display();
        log::debug!(
            "successfully created GL Display with version: {} and supported features: {:?}",
            gl_display.version_string(),
            gl_display.supported_features()
        );
        let glutin_raw_window_handle = window.as_ref().map(|w| {
            w.window_handle()
                .expect("Failed to get window handle")
                .as_raw()
        });
        log::debug!("creating gl context using raw window handle: {glutin_raw_window_handle:?}");

        let [default_attributes, fallback_attributes @ ..] =
            context_attributes_to_try(glutin_raw_window_handle);
        let gl_context = create_first_context(
            default_attributes,
            fallback_attributes,
            |context_attributes| unsafe {
                profiling::scope!("create_context");
                gl_config
                    .display()
                    .create_context(&gl_config, context_attributes)
            },
        )?;
        let not_current_gl_context = Some(gl_context);

        let mut viewport_from_window = HashMap::default();
        let mut window_from_viewport = OrderedViewportIdMap::default();
        let mut viewport_info = ViewportInfo::default();
        if let Some(window) = &window {
            viewport_from_window.insert(window.id(), ViewportId::ROOT);
            window_from_viewport.insert(ViewportId::ROOT, window.id());
            egui_winit::update_viewport_info(&mut viewport_info, egui_ctx, window, true);

            // Tell egui right away about native_pixels_per_point etc,
            // so that the app knows about it during app creation:
            let pixels_per_point = egui_winit::pixels_per_point(egui_ctx, window);

            egui_ctx.input_mut(|i| {
                i.raw
                    .viewports
                    .insert(ViewportId::ROOT, viewport_info.clone());

                i.pixels_per_point = pixels_per_point;
            });
        }

        let mut viewports = OrderedViewportIdMap::default();
        viewports.insert(
            ViewportId::ROOT,
            Viewport {
                ids: ViewportIdPair::ROOT,
                class: ViewportClass::Root,
                builder: viewport_builder,
                deferred_commands: vec![],
                info: viewport_info,
                actions_requested: Default::default(),
                pending_delta: Default::default(),
                viewport_ui_cb: None,
                gl_surface: None,
                window: window.map(Arc::new),
                egui_winit: None,
            },
        );

        // the fun part with opengl gl is that we never know whether there is an error. the context creation might have failed, but
        // it could keep working until we try to make surface current or swap buffers or something else. future glutin improvements might
        // help us start from scratch again if we fail context creation and go back to preferEgl or try with different config etc..
        // https://github.com/emilk/egui/pull/2541#issuecomment-1370767582

        let normal_size = viewports[&ViewportId::ROOT]
            .builder
            .inner_size
            .map(|size| size * egui_ctx.zoom_factor());
        let mut slf = Self {
            egui_ctx: egui_ctx.clone(),
            swap_interval,
            gl_config,
            current_gl_context: None,
            not_current_gl_context,
            current_viewport: None,
            viewports,
            viewport_from_window,
            max_texture_side: None,
            clipboard_shortcuts: native_options.clipboard_shortcuts,
            window_from_viewport,
            focused_viewport: Some(ViewportId::ROOT),
            wayland_root: (cfg!(all(feature = "wayland", target_os = "linux")) && is_wayland).then(
                || WaylandRoot {
                    normal_size: normal_size,
                    ..Default::default()
                },
            ),
        };

        slf.initialize_window(ViewportId::ROOT, event_loop)?;

        Ok(slf)
    }

    fn root_detached(&self) -> bool {
        self.wayland_root
            .as_ref()
            .is_some_and(|root| root.attachment == RootAttachment::Detached)
    }

    fn active_viewport_id(&self, window_id: WindowId) -> Option<ViewportId> {
        let id = *self.viewport_from_window.get(&window_id)?;
        let current = self
            .viewports
            .get(&id)?
            .window
            .as_ref()
            .map(|window| window.id());
        matches_current_window(window_id, current).then_some(id)
    }

    fn remember_normal_root_size(&mut self) {
        let Some(root) = &mut self.wayland_root else {
            return;
        };
        let Some(window) = &self.viewports[&ViewportId::ROOT].window else {
            return;
        };
        if !window.is_maximized() && window.fullscreen().is_none() {
            let size = window.inner_size();
            if size.width > 0 && size.height > 0 {
                let size = size.to_logical::<f32>(window.scale_factor());
                root.normal_size = Some(egui::vec2(size.width, size.height));
            }
        }
    }

    /// Prove that the context can stay alive even if the last child closes.
    #[expect(unsafe_code)]
    fn bind_offscreen_context(&mut self) -> bool {
        let Some(context) = &self.current_gl_context else {
            return false;
        };
        let Some(root) = &mut self.wayland_root else {
            return false;
        };
        if let Some(pbuffer) = &root.pbuffer {
            return match context.make_current(pbuffer) {
                Ok(()) => {
                    self.current_viewport = None;
                    true
                }
                Err(err) => {
                    log::debug!("Could not bind the Wayland EGL pbuffer: {err}");
                    false
                }
            };
        }

        #[cfg(all(feature = "wayland", target_os = "linux"))]
        if let glutin::context::PossiblyCurrentContext::Egl(egl) = context
            && egl.make_current_surfaceless().is_ok()
        {
            self.current_viewport = None;
            return true;
        }

        use glutin::surface::{PbufferSurface, SurfaceAttributesBuilder};
        if !self
            .gl_config
            .config_surface_types()
            .contains(glutin::config::ConfigSurfaceTypes::PBUFFER)
        {
            return false;
        }
        let attributes = SurfaceAttributesBuilder::<PbufferSurface>::new()
            .build(NonZeroU32::MIN, NonZeroU32::MIN);
        // SAFETY: the config belongs to this display and supports pbuffers.
        let pbuffer = unsafe {
            self.gl_config
                .display()
                .create_pbuffer_surface(&self.gl_config, &attributes)
        };
        match pbuffer.and_then(|surface| {
            context.make_current(&surface)?;
            Ok(surface)
        }) {
            Ok(surface) => {
                root.pbuffer = Some(surface);
                self.current_viewport = None;
                true
            }
            Err(err) => {
                log::debug!("Could not create or bind an offscreen Wayland EGL surface: {err}");
                false
            }
        }
    }

    fn bind_detached_context(&mut self) -> bool {
        if let Some(context) = &self.current_gl_context {
            for (id, viewport) in &self.viewports {
                if let Some(surface) = &viewport.gl_surface
                    && context.make_current(surface).is_ok()
                {
                    self.current_viewport = Some(*id);
                    return true;
                }
            }
        }
        self.bind_offscreen_context()
    }

    fn detach_root(&mut self, window_id: WindowId) {
        let root = self.wayland_root.as_mut().unwrap();
        let viewport = self.viewports.get_mut(&ViewportId::ROOT).unwrap();
        let window = viewport.window.as_ref().unwrap();
        viewport.builder.maximized = Some(window.is_maximized());
        viewport.builder.resizable = Some(window.is_resizable());
        viewport.builder.visible = Some(true);

        self.viewport_from_window.remove(&window_id);
        self.window_from_viewport.remove(&ViewportId::ROOT);
        if self.focused_viewport == Some(ViewportId::ROOT) {
            self.focused_viewport = None;
        }
        viewport.info.focused = Some(false);
        viewport.info.minimized = Some(true);
        viewport.info.occluded = Some(true);
        viewport.info.events.clear();
        viewport.actions_requested.clear();
        viewport.egui_winit = None;
        viewport.gl_surface = None;
        viewport.window = None;
        root.attachment = RootAttachment::Detached;
    }

    fn reattach_root(
        &mut self,
        event_loop: &ActiveEventLoop,
        activation_token: Option<String>,
    ) -> Result<(Arc<Window>, egui_winit::State)> {
        let viewport = &self.viewports[&ViewportId::ROOT];
        let root = self.wayland_root.as_mut().unwrap();
        let mut builder = viewport.builder.clone();
        builder.inner_size = root
            .normal_size
            .map(|size| size / self.egui_ctx.zoom_factor());
        let (window, mut info) = create_window_for_viewport(
            &self.egui_ctx,
            &self.gl_config,
            &builder,
            event_loop,
            activation_token,
        )?;
        let surface = create_window_surface(&self.gl_config, &window)?;
        let context = self.current_gl_context.as_ref().unwrap();
        // A failed bind leaves ownership of the context and the previous EGL binding intact.
        context.make_current(&surface)?;
        self.current_viewport = Some(ViewportId::ROOT);
        if let Err(err) = surface.set_swap_interval(context, self.swap_interval) {
            log::warn!("Failed to set swap interval due to error: {err}");
        }

        if let Some(size) = root.resize_increments {
            let ppp = egui_winit::pixels_per_point(&self.egui_ctx, &window);
            window.set_resize_increments(Some(winit::dpi::PhysicalSize::new(
                size.x * ppp,
                size.y * ppp,
            )));
        }
        let state = create_winit_state(
            &self.egui_ctx,
            event_loop,
            ViewportId::ROOT,
            &window,
            self.max_texture_side,
            self.clipboard_shortcuts,
        );

        let viewport = self.viewports.get_mut(&ViewportId::ROOT).unwrap();
        info.events = core::mem::take(&mut viewport.info.events);
        viewport.info = info;
        viewport.gl_surface = Some(surface);
        viewport.window = Some(Arc::clone(&window));
        self.viewport_from_window
            .insert(window.id(), ViewportId::ROOT);
        self.window_from_viewport
            .insert(ViewportId::ROOT, window.id());
        root.attachment = RootAttachment::Attached;
        Ok((window, state))
    }

    fn process_commands(
        &mut self,
        id: ViewportId,
        egui_ctx: &egui::Context,
        mut commands: Vec<egui::ViewportCommand>,
    ) {
        let Some(viewport) = self.viewports.get_mut(&id) else {
            return;
        };
        if id != ViewportId::ROOT || self.wayland_root.is_none() {
            viewport.process_commands(egui_ctx, commands);
            return;
        }
        let root = self.wayland_root.as_mut().unwrap();
        let mut all_commands = core::mem::take(&mut viewport.deferred_commands);
        all_commands.append(&mut commands);
        root.take_visibility_commands(&mut all_commands);

        use egui::ViewportCommand as Cmd;
        all_commands.retain(|command| {
            match command {
                Cmd::MinInnerSize(size) => {
                    viewport.builder.min_inner_size =
                        (size.is_finite() && *size != egui::Vec2::ZERO).then_some(*size)
                }
                Cmd::MaxInnerSize(size) => {
                    viewport.builder.max_inner_size = size.is_finite().then_some(*size)
                }
                Cmd::Resizable(value) => viewport.builder.resizable = Some(*value),
                Cmd::InnerSize(size) if viewport.info.maximized != Some(true) => {
                    root.normal_size = Some(*size * egui_ctx.zoom_factor())
                }
                Cmd::ResizeIncrements(size) => root.resize_increments = *size,
                Cmd::Title(title) => viewport.builder.title = Some(title.clone()),
                Cmd::Decorations(value) => viewport.builder.decorations = Some(*value),
                Cmd::Transparent(value) => viewport.builder.transparent = Some(*value),
                Cmd::Close if root.attachment == RootAttachment::Detached => {
                    viewport.info.events.push(egui::ViewportEvent::Close);
                    egui_ctx.request_repaint_of(ViewportId::ROOT);
                    return false;
                }
                Cmd::CancelClose | Cmd::RequestPaintWhileHidden
                    if root.attachment == RootAttachment::Detached =>
                {
                    return false;
                }
                _ => {}
            }
            true
        });
        viewport.process_commands(egui_ctx, all_commands);
    }

    /// Create a surface, window, and winit integration for all viewports lacking any of that.
    ///
    /// Errors will be logged.
    fn initialize_all_windows(&mut self, event_loop: &ActiveEventLoop) {
        profiling::function_scope!();

        let viewports: Vec<ViewportId> = self.viewports.keys().copied().collect();

        for viewport_id in viewports {
            if let Err(err) = self.initialize_window(viewport_id, event_loop) {
                log::error!("Failed to initialize a window for viewport {viewport_id:?}: {err}");
            }
        }
    }

    /// Create a surface, window, and winit integration for the viewport, if missing.
    pub(crate) fn initialize_window(
        &mut self,
        viewport_id: ViewportId,
        event_loop: &ActiveEventLoop,
    ) -> Result {
        profiling::function_scope!();

        if viewport_id == ViewportId::ROOT && self.root_detached() {
            return Ok(());
        }

        let viewport = self
            .viewports
            .get_mut(&viewport_id)
            .expect("viewport doesn't exist");

        let new_window = viewport.window.is_none();
        let window = if let Some(window) = &mut viewport.window {
            window
        } else {
            log::debug!("Creating a window for viewport {viewport_id:?}");
            let (window, viewport_info) = create_window_for_viewport(
                &self.egui_ctx,
                &self.gl_config,
                &viewport.builder,
                event_loop,
                None,
            )?;
            viewport.info = viewport_info;
            viewport.window.insert(window)
        };

        viewport.egui_winit.get_or_insert_with(|| {
            create_winit_state(
                &self.egui_ctx,
                event_loop,
                viewport_id,
                window,
                self.max_texture_side,
                self.clipboard_shortcuts,
            )
        });

        if viewport.gl_surface.is_none() {
            log::debug!("Creating a gl_surface for viewport {viewport_id:?}");
            let gl_surface = create_window_surface(&self.gl_config, window)?;

            if self.wayland_root.is_some()
                && let Some(context) = &self.current_gl_context
            {
                // A failed child bind must not consume the context needed to restore the root.
                context.make_current(&gl_surface)?;
            } else {
                let not_current_context =
                    if let Some(not_current_context) = self.not_current_gl_context.take() {
                        not_current_context
                    } else {
                        self.current_viewport = None;
                        self.current_gl_context
                            .take()
                            .unwrap()
                            .make_not_current()
                            .unwrap()
                    };
                self.current_gl_context = Some(not_current_context.make_current(&gl_surface)?);
            }
            self.current_viewport = Some(viewport_id);
            if let Err(err) = gl_surface.set_swap_interval(
                self.current_gl_context.as_ref().unwrap(),
                self.swap_interval,
            ) {
                log::warn!("Failed to set swap interval due to error: {err}");
            }

            // we will reach this point only once in most platforms except android.
            // create window/surface/make context current once and just use them forever.

            viewport.gl_surface = Some(gl_surface);
        }

        if let Some(old) = self.window_from_viewport.insert(viewport_id, window.id())
            && old != window.id()
        {
            self.viewport_from_window.remove(&old);
        }
        self.viewport_from_window.insert(window.id(), viewport_id);

        if new_window {
            // A hidden viewport may need to paint before it becomes visible.
            // Apply commands queued during creation before its first redraw.
            viewport.process_commands(&self.egui_ctx, Vec::new());
        }

        Ok(())
    }

    /// only applies for android. but we basically drop surface + window and make context not current
    fn on_suspend(&mut self) -> Result {
        log::debug!("received suspend event. dropping window and surface");
        for viewport in self.viewports.values_mut() {
            viewport.gl_surface = None;
            viewport.window = None;
        }
        self.current_viewport = None;
        if let Some(current) = self.current_gl_context.take() {
            log::debug!("context is current, so making it non-current");
            self.not_current_gl_context = Some(current.make_not_current()?);
        } else {
            log::debug!("context is already not current??? could be duplicate suspend event");
        }
        Ok(())
    }

    fn viewport(&self, viewport_id: ViewportId) -> &Viewport {
        self.viewports
            .get(&viewport_id)
            .expect("viewport doesn't exist")
    }

    fn window_opt(&self, viewport_id: ViewportId) -> Option<Arc<Window>> {
        self.viewport(viewport_id).window.clone()
    }

    fn window(&self, viewport_id: ViewportId) -> Arc<Window> {
        self.window_opt(viewport_id)
            .expect("winit window doesn't exist")
    }

    fn resize(&mut self, viewport_id: ViewportId, physical_size: winit::dpi::PhysicalSize<u32>) {
        let width_px = NonZeroU32::new(physical_size.width).unwrap_or(NonZeroU32::MIN);
        let height_px = NonZeroU32::new(physical_size.height).unwrap_or(NonZeroU32::MIN);

        if let Some(viewport) = self.viewports.get(&viewport_id)
            && let Some(gl_surface) = &viewport.gl_surface
        {
            change_gl_context(
                &mut self.current_gl_context,
                &mut self.not_current_gl_context,
                &mut self.current_viewport,
                viewport_id,
                gl_surface,
            );
            gl_surface.resize(
                self.current_gl_context
                    .as_ref()
                    .expect("failed to get current context to resize surface"),
                width_px,
                height_px,
            );
        }
    }

    fn get_proc_address(&self, addr: &core::ffi::CStr) -> *const core::ffi::c_void {
        self.gl_config.display().get_proc_address(addr)
    }

    /// Unbind `dying` before its `gl_surface` / native Wayland window are dropped,
    /// so `eglDestroySurface` is never deferred past `wl_surface_destroy`.
    fn unbind_surface_before_drop(
        &mut self,
        dying: ViewportId,
        keep: Option<&OrderedViewportIdMap<ViewportOutput>>,
    ) {
        if self.current_viewport != Some(dying) {
            return;
        }
        self.current_viewport = None;

        if let Some(context) = &self.current_gl_context {
            let preferred = (dying != ViewportId::ROOT
                && keep.is_none_or(|out| out.contains_key(&ViewportId::ROOT)))
            .then_some(ViewportId::ROOT);
            for id in preferred.into_iter().chain(
                self.viewports
                    .keys()
                    .copied()
                    .filter(|id| *id != dying && keep.is_none_or(|out| out.contains_key(id))),
            ) {
                if let Some(surface) = self
                    .viewports
                    .get(&id)
                    .and_then(|vp| vp.gl_surface.as_ref())
                    && context.make_current(surface).is_ok()
                {
                    self.current_viewport = Some(id);
                    return;
                }
            }
        }

        if self.wayland_root.is_some() && self.bind_offscreen_context() {
            return;
        }

        if let Some(current) = self.current_gl_context.take() {
            match current.make_not_current() {
                Ok(not_current) => self.not_current_gl_context = Some(not_current),
                Err(err) => log::warn!("Failed to unbind GL context before dropping viewport: {err}"),
            }
        }
    }

    pub(crate) fn remove_viewports_not_in(
        &mut self,
        viewport_output: &OrderedViewportIdMap<ViewportOutput>,
    ) {
        if let Some(current_viewport) = self.current_viewport
            && !viewport_output.contains_key(&current_viewport)
        {
            self.unbind_surface_before_drop(current_viewport, Some(viewport_output));
        }

        // GC old viewports
        self.viewports
            .retain(|id, _| viewport_output.contains_key(id));
        self.viewport_from_window
            .retain(|_, id| viewport_output.contains_key(id));
        self.window_from_viewport
            .retain(|id, _| viewport_output.contains_key(id));
    }

    fn handle_viewport_output(
        &mut self,
        event_loop: &ActiveEventLoop,
        egui_ctx: &egui::Context,
        mut viewport_output: OrderedViewportIdMap<ViewportOutput>,
    ) {
        profiling::function_scope!();

        retain_registered_viewports(&mut viewport_output, &self.viewports);
        self.remove_viewports_not_in(&viewport_output);

        for (
            viewport_id,
            ViewportOutput {
                parent,
                class,
                builder,
                viewport_ui_cb,
                commands,
                repaint_delay: _, // ignored - we listened to the repaint callback instead
            },
        ) in viewport_output
        {
            let ids = ViewportIdPair::from_self_and_parent(viewport_id, parent);

            let viewport = initialize_or_update_viewport(
                &mut self.viewports,
                &mut self.current_viewport,
                ids,
                class,
                builder,
                viewport_ui_cb,
            );

            let old_inner_size = viewport.window.as_ref().map(|window| window.inner_size());

            self.process_commands(viewport_id, egui_ctx, commands);
            let viewport = &self.viewports[&viewport_id];

            // For Wayland : https://github.com/emilk/egui/issues/4196
            if cfg!(target_os = "linux")
                && let Some(window) = &viewport.window
                && let Some(old_inner_size) = old_inner_size
            {
                let new_inner_size = window.inner_size();
                if new_inner_size != old_inner_size {
                    self.resize(viewport_id, new_inner_size);
                }
            }
        }

        // Create windows for any new viewports:
        self.initialize_all_windows(event_loop);
    }
}

fn retain_registered_viewports(
    output: &mut OrderedViewportIdMap<ViewportOutput>,
    native_viewports: &OrderedViewportIdMap<Viewport>,
) {
    output.retain(|id, viewport| {
        if *id == ViewportId::ROOT || viewport.class != ViewportClass::Root {
            return true;
        }

        // Egui can report an immediate viewport as Root. Its inline renderer
        // has already registered it as Immediate before emitting this output.
        if native_viewports
            .get(id)
            .is_some_and(|native| native.class == ViewportClass::Immediate)
        {
            viewport.class = ViewportClass::Immediate;
            return true;
        }

        // A repaint request can create default egui state for a closed child.
        // Wait for show_viewport_* to declare it before creating a window.
        false
    });
}

fn create_winit_state(
    egui_ctx: &egui::Context,
    event_loop: &ActiveEventLoop,
    viewport_id: ViewportId,
    window: &Window,
    max_texture_side: Option<usize>,
    clipboard_shortcuts: bool,
) -> egui_winit::State {
    let mut state = egui_winit::State::new(
        egui_ctx.clone(),
        viewport_id,
        event_loop,
        Some(window.scale_factor() as f32),
        event_loop.system_theme(),
        max_texture_side,
    );
    state.set_clipboard_shortcuts(clipboard_shortcuts);
    state
}

#[expect(unsafe_code)]
fn create_window_surface(
    config: &glutin::config::Config,
    window: &Window,
) -> Result<glutin::surface::Surface<glutin::surface::WindowSurface>> {
    let size = window.inner_size();
    let attributes =
        glutin::surface::SurfaceAttributesBuilder::<glutin::surface::WindowSurface>::new().build(
            window
                .window_handle()
                .expect("Failed to get window handle")
                .as_raw(),
            NonZeroU32::new(size.width).unwrap_or(NonZeroU32::MIN),
            NonZeroU32::new(size.height).unwrap_or(NonZeroU32::MIN),
        );
    // SAFETY: the window lives alongside the surface, and config belongs to this display.
    Ok(unsafe {
        config
            .display()
            .create_window_surface(config, &attributes)?
    })
}

fn initialize_or_update_viewport<'a>(
    viewports: &'a mut OrderedViewportIdMap<Viewport>,
    current_viewport: &mut Option<ViewportId>,
    ids: ViewportIdPair,
    class: ViewportClass,
    mut builder: ViewportBuilder,
    viewport_ui_cb: Option<Arc<dyn Fn(&mut egui::Ui) + Send + Sync>>,
) -> &'a mut Viewport {
    profiling::function_scope!();

    use std::collections::btree_map::Entry;

    if builder.icon.is_none() {
        // Inherit icon from parent
        builder.icon = viewports
            .get_mut(&ids.parent)
            .and_then(|vp| vp.builder.icon.clone());
    }

    let root_transparent = viewports
        .get(&ViewportId::ROOT)
        .and_then(|viewport| viewport.builder.transparent);

    match viewports.entry(ids.this) {
        Entry::Vacant(entry) => {
            // New viewport:
            if ids.this != ViewportId::ROOT && builder.transparent.is_none() {
                // Child viewports inherit the root setting unless they explicitly override it.
                builder.transparent = root_transparent;
            }
            log::debug!("Creating new viewport {:?} ({:?})", ids.this, builder.title);
            entry.insert(Viewport {
                ids,
                class,
                builder,
                deferred_commands: vec![],
                info: Default::default(),
                actions_requested: Default::default(),
                pending_delta: Default::default(),
                viewport_ui_cb,
                window: None,
                egui_winit: None,
                gl_surface: None,
            })
        }

        Entry::Occupied(mut entry) => {
            // Patch an existing viewport:
            let viewport = entry.get_mut();

            viewport.ids.parent = ids.parent;
            viewport.class = class;
            viewport.viewport_ui_cb = viewport_ui_cb;

            let (mut delta_commands, recreate) = viewport.builder.patch(builder);

            if recreate {
                log::debug!(
                    "Recreating window for viewport {:?} ({:?})",
                    ids.this,
                    viewport.builder.title
                );
                viewport.gl_surface = None;
                viewport.egui_winit = None;
                viewport.window = None;
                if *current_viewport == Some(ids.this) {
                    *current_viewport = None;
                }
            }

            viewport.deferred_commands.append(&mut delta_commands);

            entry.into_mut()
        }
    }
}

/// Is this viewport, or any of its (transitive) descendant viewports, visible?
///
/// Immediate viewports are rendered inline while their parent's UI runs, so even
/// if this viewport's window is occluded or minimized we must still run its UI to
/// give any visible descendant a chance to be painted.
fn is_viewport_or_descendant_visible(
    viewports: &OrderedViewportIdMap<Viewport>,
    viewport_id: ViewportId,
) -> bool {
    let Some(viewport) = viewports.get(&viewport_id) else {
        return false;
    };
    if viewport.info.visible().unwrap_or(true) {
        return true;
    }
    viewports.values().any(|child| {
        child.ids.parent == viewport_id
            && child.ids.this != viewport_id // ROOT is its own parent; avoid self-recursion.
            && is_viewport_or_descendant_visible(viewports, child.ids.this)
    })
}

/// This is called (via a callback) by user code to render immediate viewports,
/// i.e. viewport that are directly nested inside a parent viewport.
fn render_immediate_viewport(
    egui_ctx: &egui::Context,
    glutin: &RefCell<GlutinWindowContext>,
    painter: &RefCell<egui_glow::Painter>,
    beginning: Instant,
    immediate_viewport: ImmediateViewport<'_>,
) {
    profiling::function_scope!();

    let ImmediateViewport {
        ids,
        builder,
        mut viewport_ui_cb,
    } = immediate_viewport;

    let viewport_id = ids.this;

    {
        let mut glutin = glutin.borrow_mut();
        let glutin = &mut *glutin;

        initialize_or_update_viewport(
            &mut glutin.viewports,
            &mut glutin.current_viewport,
            ids,
            ViewportClass::Immediate,
            builder,
            None,
        );

        let ret = event_loop_context::with_current_event_loop(|event_loop| {
            glutin.initialize_window(viewport_id, event_loop)
        });

        if let Some(Err(err)) = ret {
            log::error!(
                "Failed to initialize a window for immediate viewport {viewport_id:?}: {err}"
            );
            return;
        }
    }

    let input = {
        let mut glutin = glutin.borrow_mut();

        let Some(viewport) = glutin.viewports.get_mut(&viewport_id) else {
            return;
        };
        let (Some(egui_winit), Some(window)) = (&mut viewport.egui_winit, &viewport.window) else {
            return;
        };
        egui_winit::update_viewport_info(&mut viewport.info, egui_ctx, window, false);

        let mut raw_input = egui_winit.take_egui_input(window);
        raw_input.viewports = glutin
            .viewports
            .iter()
            .map(|(id, viewport)| (*id, viewport.info.clone()))
            .collect();
        raw_input.time = Some(beginning.elapsed().as_secs_f64());
        raw_input
    };

    // ---------------------------------------------------
    // Call the user ui-code, which could re-entrantly call this function again!
    // No locks may be hold while calling this function.

    let egui::FullOutput {
        platform_output,
        textures_delta,
        shapes,
        pixels_per_point,
        viewport_output,
    } = egui_ctx.run_ui(input, |ui| {
        viewport_ui_cb(ui);
    });

    // ---------------------------------------------------

    let clipped_primitives = egui_ctx.tessellate(shapes, pixels_per_point);

    let mut glutin = glutin.borrow_mut();

    let GlutinWindowContext {
        current_gl_context,
        not_current_gl_context,
        current_viewport,
        viewports,
        ..
    } = &mut *glutin;

    let Some(viewport) = viewports.get_mut(&viewport_id) else {
        warn!("Viewport disappeared unexpectedly!");
        return;
    };
    viewport.pending_delta.append(textures_delta);

    viewport.info.events.clear(); // they should have been processed

    let (Some(egui_winit), Some(window), Some(gl_surface)) = (
        &mut viewport.egui_winit,
        &viewport.window,
        &viewport.gl_surface,
    ) else {
        return;
    };

    let screen_size_in_pixels: [u32; 2] = window.inner_size().into();

    change_gl_context(
        current_gl_context,
        not_current_gl_context,
        current_viewport,
        viewport_id,
        gl_surface,
    );

    let current_gl_context = current_gl_context.as_ref().unwrap();

    if !gl_surface.is_current(current_gl_context) {
        log::error!(
            "egui::show_viewport_immediate: viewport {:?} ({:?}) was not created on main thread.",
            viewport.ids.this,
            viewport.builder.title
        );
    }

    egui_glow::painter::clear(
        painter.borrow().gl(),
        screen_size_in_pixels,
        [0.0, 0.0, 0.0, 0.0],
    );

    painter.borrow_mut().paint_and_update_textures(
        screen_size_in_pixels,
        pixels_per_point,
        &clipped_primitives,
        &mut viewport.pending_delta,
    );

    {
        profiling::scope!("swap_buffers");
        if let Err(err) = gl_surface.swap_buffers(current_gl_context) {
            log::error!("swap_buffers failed: {err}");
        }
    }

    egui_winit.handle_platform_output(window, platform_output);

    event_loop_context::with_current_event_loop(|event_loop| {
        glutin.handle_viewport_output(event_loop, egui_ctx, viewport_output);
    });
}

/// The OpenGL contexts to ask for, in order of preference.
///
/// 1. glutin's default, which is OpenGL 3.3 core.
/// 2. OpenGL ES 2.0, for drivers that have no desktop OpenGL 3.3.
/// 3. A compatibility profile without a minimum version. Drivers answer it with the newest
///    version they support (e.g. OpenGL 3.1 on Intel HD Graphics 3000 under Windows), which
///    `egui_glow` can use. This saves drivers that reject 3.3 core and cannot make ES contexts
///    through WGL either.
fn context_attributes_to_try(
    raw_window_handle: Option<raw_window_handle::RawWindowHandle>,
) -> [glutin::context::ContextAttributes; 3] {
    use glutin::context::{ContextApi, ContextAttributesBuilder, GlProfile};

    [
        ContextAttributesBuilder::new().build(raw_window_handle),
        ContextAttributesBuilder::new()
            .with_context_api(ContextApi::Gles(None))
            .build(raw_window_handle),
        ContextAttributesBuilder::new()
            .with_profile(GlProfile::Compatibility)
            .build(raw_window_handle),
    ]
}

/// Call `create` with `first`, then with each of `fallbacks` until one succeeds.
///
/// Logs every failure, and returns the last error if none succeeds.
fn create_first_context<A: core::fmt::Debug, T, E: core::fmt::Display>(
    first: A,
    fallbacks: impl IntoIterator<Item = A>,
    mut create: impl FnMut(&A) -> core::result::Result<T, E>,
) -> core::result::Result<T, E> {
    let mut result = create(&first);
    let mut attributes = first;
    for fallback in fallbacks {
        let Err(err) = &result else {
            break;
        };
        log::warn!(
            "Failed to create context using context attributes {attributes:?} due to error: {err}"
        );
        log::debug!("Retrying with fallback context attributes: {fallback:?}");
        result = create(&fallback);
        attributes = fallback;
    }
    result
}

#[cfg(feature = "__screenshot")]
fn save_screenshot_and_exit(
    path: &str,
    painter: &egui_glow::Painter,
    screen_size_in_pixels: [u32; 2],
) {
    assert!(
        egui::load::has_extension(path, "png"),
        "Expected EFRAME_SCREENSHOT_TO to end with '.png', got {path:?}"
    );
    let screenshot = painter.read_screen_rgba(screen_size_in_pixels);
    image::save_buffer(
        path,
        screenshot.as_raw(),
        screenshot.width() as u32,
        screenshot.height() as u32,
        image::ColorType::Rgba8,
    )
    .unwrap_or_else(|err| {
        panic!("Failed to save screenshot to {path:?}: {err}");
    });
    log::info!("Screenshot saved to {path:?}.");

    #[expect(clippy::exit)]
    std::process::exit(0);
}

struct ViewportPaintCheck {
    mode: PassMode,
    viewport_id: ViewportId,
    is_first_frame: bool,
    window_invisible_or_minimized: bool,
    viewport_info_visible: Option<bool>,
    wants_paint: bool,
    has_screenshot: bool,
    logic_only_root_ui: bool,
}

fn should_paint_viewport(check: ViewportPaintCheck) -> bool {
    let is_root = check.viewport_id == ViewportId::ROOT;
    let wants_pixels = check.wants_paint && (!is_root || check.has_screenshot);
    let allow_first_root_frame = is_root && check.is_first_frame;
    (check.mode == PassMode::Full
        && (allow_first_root_frame
            || (!check.window_invisible_or_minimized
                && check.viewport_info_visible.unwrap_or(true))))
        || (wants_pixels && !check.logic_only_root_ui)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_first_frame_paints_while_window_starts_hidden() {
        assert!(should_paint_viewport(ViewportPaintCheck {
            mode: PassMode::Full,
            viewport_id: ViewportId::ROOT,
            is_first_frame: true,
            window_invisible_or_minimized: true,
            viewport_info_visible: None,
            wants_paint: false,
            has_screenshot: false,
            logic_only_root_ui: false,
        }));
    }

    #[test]
    fn root_first_frame_paints_even_if_viewport_info_reports_not_visible() {
        // On X11, an unmapped root window (`with_visible(false)`) can report
        // `Occluded(true)` or `minimized == Some(true)` before frame 1 paints
        // and `EpiIntegration::post_rendering` calls `window.set_visible(true)`.
        assert!(should_paint_viewport(ViewportPaintCheck {
            mode: PassMode::Full,
            viewport_id: ViewportId::ROOT,
            is_first_frame: true,
            window_invisible_or_minimized: true,
            viewport_info_visible: Some(false),
            wants_paint: false,
            has_screenshot: false,
            logic_only_root_ui: false,
        }));
    }

    #[test]
    fn hidden_root_after_first_frame_does_not_paint_even_with_paint_while_hidden() {
        assert!(!should_paint_viewport(ViewportPaintCheck {
            mode: PassMode::Full,
            viewport_id: ViewportId::ROOT,
            is_first_frame: false,
            window_invisible_or_minimized: true,
            viewport_info_visible: Some(true),
            wants_paint: false,
            has_screenshot: false,
            logic_only_root_ui: false,
        }));
        assert!(!should_paint_viewport(ViewportPaintCheck {
            mode: PassMode::Full,
            viewport_id: ViewportId::ROOT,
            is_first_frame: false,
            window_invisible_or_minimized: true,
            viewport_info_visible: Some(true),
            wants_paint: true,
            has_screenshot: false,
            logic_only_root_ui: false,
        }));
    }

    #[test]
    fn hidden_root_with_screenshot_paints_unless_logic_only() {
        assert!(should_paint_viewport(ViewportPaintCheck {
            mode: PassMode::Full,
            viewport_id: ViewportId::ROOT,
            is_first_frame: false,
            window_invisible_or_minimized: true,
            viewport_info_visible: Some(false),
            wants_paint: true,
            has_screenshot: true,
            logic_only_root_ui: false,
        }));
        assert!(!should_paint_viewport(ViewportPaintCheck {
            mode: PassMode::LogicOnly,
            viewport_id: ViewportId::ROOT,
            is_first_frame: false,
            window_invisible_or_minimized: true,
            viewport_info_visible: Some(false),
            wants_paint: true,
            has_screenshot: true,
            logic_only_root_ui: true,
        }));
    }

    #[test]
    fn hidden_child_on_first_frame_requires_paint_while_hidden() {
        let child = ViewportId::from_hash_of("overlay");
        assert!(!should_paint_viewport(ViewportPaintCheck {
            mode: PassMode::Full,
            viewport_id: child,
            is_first_frame: true,
            window_invisible_or_minimized: true,
            viewport_info_visible: Some(true),
            wants_paint: false,
            has_screenshot: false,
            logic_only_root_ui: false,
        }));
        assert!(should_paint_viewport(ViewportPaintCheck {
            mode: PassMode::Full,
            viewport_id: child,
            is_first_frame: true,
            window_invisible_or_minimized: true,
            viewport_info_visible: Some(true),
            wants_paint: true,
            has_screenshot: false,
            logic_only_root_ui: false,
        }));
    }

    #[test]
    fn repaint_of_undeclared_child_does_not_create_a_native_window() {
        let ctx = egui::Context::default();
        ctx.set_embed_viewports(false);
        let overlay = ViewportId::from_hash_of("overlay");
        let timer = ViewportId::from_hash_of("timer");
        let popup = ViewportId::from_hash_of("popup");
        let mut native = OrderedViewportIdMap::default();
        let popup_ids = ViewportIdPair::from_self_and_parent(popup, ViewportId::ROOT);
        initialize_or_update_viewport(
            &mut native,
            &mut None,
            popup_ids,
            ViewportClass::Immediate,
            ViewportBuilder::default(),
            None,
        );

        ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.ctx()
                .show_viewport_deferred(timer, ViewportBuilder::default(), |_, _| {});
        })
        .drop_without_applying_deltas();

        let mut input = egui::RawInput {
            viewport_id: timer,
            ..Default::default()
        };
        input.viewports.insert(
            timer,
            ViewportInfo {
                parent: Some(ViewportId::ROOT),
                ..Default::default()
            },
        );
        let mut result = ctx.run_ui(input, |ui| {
            ui.ctx().request_repaint_of(overlay);
            ui.ctx().request_repaint_of(popup);
        });
        assert!(result.viewport_output[&overlay].class == ViewportClass::Root);

        retain_registered_viewports(&mut result.viewport_output, &native);

        assert!(!result.viewport_output.contains_key(&overlay));
        assert!(result.viewport_output.contains_key(&ViewportId::ROOT));
        assert!(result.viewport_output[&timer].class == ViewportClass::Deferred);
        assert!(result.viewport_output[&popup].class == ViewportClass::Immediate);
        result.drop_without_applying_deltas();
    }

    #[test]
    fn context_attributes_end_with_compatibility_profile() {
        let attempts = context_attributes_to_try(None).map(|attributes| format!("{attributes:?}"));
        assert!(attempts[0].contains("profile: None") && attempts[0].contains("api: None"));
        assert!(attempts[1].contains("api: Some(Gles(None))"));
        assert!(
            attempts[2].contains("profile: Some(Compatibility)")
                && attempts[2].contains("api: None"),
            "the last resort asks for a compatibility profile of any version: {}",
            attempts[2]
        );
    }

    #[test]
    fn create_first_context_stops_at_first_success() {
        let mut tried = vec![];
        let result: Result<&str, String> = create_first_context("core", ["es", "compat"], |&a| {
            tried.push(a);
            if a == "es" {
                Ok(a)
            } else {
                Err(format!("{a} failed"))
            }
        });
        assert_eq!(result, Ok("es"));
        assert_eq!(tried, ["core", "es"]);
    }

    #[test]
    fn create_first_context_tries_every_fallback_and_returns_last_error() {
        let mut tried = vec![];
        let result: Result<(), String> = create_first_context("core", ["es", "compat"], |&a| {
            tried.push(a);
            Err(format!("{a} failed"))
        });
        assert_eq!(result, Err("compat failed".to_owned()));
        assert_eq!(tried, ["core", "es", "compat"]);

        let mut tried = vec![];
        let result: Result<&str, String> = create_first_context("core", ["es", "compat"], |&a| {
            tried.push(a);
            if a == "compat" {
                Ok(a)
            } else {
                Err(format!("{a} failed"))
            }
        });
        assert_eq!(result, Ok("compat"));
        assert_eq!(tried, ["core", "es", "compat"]);
    }
}

#[cfg(test)]
mod wayland_root_tests {
    use super::*;

    #[test]
    fn last_visibility_command_wins() {
        use egui::ViewportCommand::Visible;

        let mut root = WaylandRoot::default();
        let mut commands = vec![Visible(false), Visible(true)];
        root.take_visibility_commands(&mut commands);
        assert_eq!(root.take_transition(), None);
        assert!(commands.is_empty());

        commands.extend([Visible(true), Visible(false)]);
        root.take_visibility_commands(&mut commands);
        assert_eq!(root.take_transition(), Some(RootAttachment::Detached));
        assert_eq!(root.attachment, RootAttachment::Attached);

        root.attachment = RootAttachment::Detached;
        commands.push(Visible(true));
        root.take_visibility_commands(&mut commands);
        assert_eq!(root.take_transition(), Some(RootAttachment::Attached));
        assert_eq!(root.attachment, RootAttachment::Detached);
    }

    #[test]
    fn rejects_stale_native_ids() {
        let old = WindowId::from(1);
        let new = WindowId::from(2);
        assert!(!matches_current_window(old, None));
        assert!(!matches_current_window(old, Some(new)));
        assert!(matches_current_window(new, Some(new)));
    }

    #[test]
    fn detached_close_exits_without_destroyed_event() {
        assert_eq!(root_close_result(false, true), EventResult::CloseRequested);
        assert_eq!(root_close_result(true, false), EventResult::Wait);
        assert_eq!(root_close_result(true, true), EventResult::CloseAndExit);
    }
}
