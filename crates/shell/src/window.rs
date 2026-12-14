use std::any::Any;
use std::sync::Arc;
use std::task::Waker;

use anyrender::WindowRenderer;
use apace_dom::Document;
use apace_paint::PaintCache;
use apace_traits::events::{
    ApacePointerEvent, ApacePointerId, ApaceWheelDelta, ApaceWheelEvent, ApaceWheelPhase,
    ApaceWheelSource, MouseEventButton, MouseEventButtons, PointerCoords, PointerDetails, UiEvent,
};
use apace_traits::shell::Viewport;
use atomic_refcell::AtomicRefCell;
use web_time::Instant;
use wingy::dpi::{LogicalPosition, PhysicalInsets, PhysicalPosition, PhysicalSize};
use wingy::event::{ButtonSource, ElementState, Modifiers, MouseButton, WindowEvent};
use wingy::event_loop::ActiveEventLoop;
use wingy::keyboard::{KeyCode, PhysicalKey};
use wingy::window::{Theme, Window, WindowAttributes, WindowId};

use crate::ApaceShellProvider;
#[cfg(feature = "accessibility")]
use crate::accessibility::AccessibilityState;
use crate::convert_events::{
    button_source_to_apace, color_scheme_to_theme, pointer_kind_to_apace, pointer_source_to_apace,
    pointer_source_to_apace_details, theme_to_color_scheme, wingy_ime_to_apace,
    wingy_key_event_to_apace, wingy_modifiers_to_kbt_modifiers,
};
use crate::event::{ApaceShellEvent, ApaceShellProxy, create_waker};
use crate::frame_profile::{FrameProfile, FrameTimer};

// Ignore safe_area_insets on macOS because we don't want to avoid
// drawing in the titlebar.
#[cfg(target_os = "macos")]
fn get_safe_area_insets(_window: &dyn Window) -> PhysicalInsets<u32> {
    Default::default()
}
#[cfg(not(target_os = "macos"))]
fn get_safe_area_insets(window: &dyn Window) -> PhysicalInsets<u32> {
    window.safe_area()
}

fn content_size(size: PhysicalSize<u32>, insets: PhysicalInsets<u32>) -> (u32, u32) {
    (
        size.width
            .saturating_sub(insets.left)
            .saturating_sub(insets.right),
        size.height
            .saturating_sub(insets.top)
            .saturating_sub(insets.bottom),
    )
}

pub struct WindowConfig<Rend: WindowRenderer> {
    doc: Box<dyn Document>,
    pub(crate) attributes: WindowAttributes,
    renderer: Rend,
    group_sink: Option<apace_paint::WindowGroupSink<Rend>>,
}

impl<Rend: WindowRenderer> WindowConfig<Rend> {
    pub fn new(doc: Box<dyn Document>, renderer: Rend) -> Self {
        Self::with_attributes(doc, renderer, WindowAttributes::default())
    }

    pub fn with_attributes(
        doc: Box<dyn Document>,
        renderer: Rend,
        attributes: WindowAttributes,
    ) -> Self {
        WindowConfig {
            doc,
            attributes,
            renderer,
            group_sink: None,
        }
    }

    /// Install a group sink before the first frame, including resume.
    pub fn with_group_sink(mut self, sink: apace_paint::WindowGroupSink<Rend>) -> Self {
        self.group_sink = Some(sink);
        self
    }
}

#[derive(PartialEq)]
struct PaintStamp {
    document: usize,
    focus: Option<apace_dom::NodeId>,
    epoch: u64,
    viewport: Viewport,
    scroll: (f64, f64),
    origin: (u32, u32),
}

// Only scan sources on the first repeated stamp. Continuous changes
// never pay for an extra tree traversal.
#[derive(Default)]
struct IdlePaint {
    stamp: Option<PaintStamp>,
    eligible: Option<bool>,
}

impl IdlePaint {
    fn stamp(doc: &apace_dom::BaseDocument, origin: (u32, u32)) -> Option<PaintStamp> {
        let tools = doc.devtools();
        if doc.has_text_selection()
            || !doc.top_layers().is_empty()
            || doc.hovered_scrollbar().is_some()
            || doc.scrollbar_drag_target().is_some()
            || tools.show_layout
            || tools.highlight_hover
            || tools.highlight_node.is_some()
        {
            return None;
        }
        let scroll = doc.viewport_scroll();
        Some(PaintStamp {
            document: doc.id(),
            focus: doc.get_focussed_node_id(),
            epoch: doc.tree().paint_epoch(),
            viewport: doc.viewport().clone(),
            scroll: (scroll.x, scroll.y),
            origin,
        })
    }

    fn record(&mut self, doc: &apace_dom::BaseDocument, origin: (u32, u32)) {
        let Some(stamp) = Self::stamp(doc, origin) else {
            *self = Self::default();
            return;
        };
        if self.stamp.as_ref() != Some(&stamp) {
            self.stamp = Some(stamp);
            self.eligible = None;
        }
    }

    fn matches(&mut self, doc: &apace_dom::BaseDocument, origin: (u32, u32)) -> bool {
        let Some(stamp) = Self::stamp(doc, origin) else {
            *self = Self::default();
            return false;
        };
        if self.stamp.as_ref() != Some(&stamp) {
            self.stamp = Some(stamp);
            self.eligible = None;
            return false;
        }
        *self
            .eligible
            .get_or_insert_with(|| doc.has_static_paint_sources())
    }
}

pub struct View<Rend: WindowRenderer> {
    pub doc: Box<dyn Document>,

    pub renderer: Rend,
    /// Geometry and display lists retained across redraws, including resume.
    pub paint_cache: PaintCache,
    idle_paint: IdlePaint,
    group_sink: Option<apace_paint::WindowGroupSink<Rend>>,
    pub frame_profile: FrameProfile,
    pub waker: Option<Waker>,

    pub proxy: ApaceShellProxy,
    pub window: Arc<dyn Window>,

    /// The state of the keyboard modifiers (ctrl, shift, etc). Wingy/Tao don't track these for us
    /// so we need to store them in order to have access to them when processing keypress events
    pub theme_override: Option<Theme>,
    pub keyboard_modifiers: Modifiers,
    pub buttons: MouseEventButtons,
    pub pointer_pos: PhysicalPosition<f64>,
    /// The non-mouse pointers (touch/pen) that are currently pressed, in the
    /// order they were pressed.
    ///
    /// This serves two purposes:
    /// - Multi-touch: it is cloned (cheaply, via [`Arc`]) into every dispatched
    ///   [`ApacePointerEvent`] so that touch events can report all concurrent touches via their
    ///   `touches` list.
    /// - Cancellation detection: wingy signals a cancelled touch with a
    ///   [`WindowEvent::PointerLeft`] that is *not* preceded by a [`WindowEvent::PointerButton`]
    ///   with [`ElementState::Released`]. If a pointer is still in this list when it leaves, it
    ///   was cancelled.
    ///
    /// The events stored here always have an empty `active_pointers` list to
    /// avoid a reference cycle.
    pub active_events: Arc<AtomicRefCell<Vec<ApacePointerEvent>>>,
    pub animation_timer: Option<Instant>,
    pub is_visible: bool,
    pub safe_area_insets: PhysicalInsets<u32>,

    #[cfg(target_arch = "wasm32")]
    pending_resize: Option<wingy::dpi::PhysicalSize<u32>>,
    #[cfg(target_arch = "wasm32")]
    last_resize_at: Option<web_time::Instant>,
    /// True iff a setTimeout has been scheduled and not yet observed by
    /// `apply_pending_resize_if_settled`. Prevents the timer storm that would
    /// otherwise allocate a fresh `Closure` per resize event during a drag.
    #[cfg(target_arch = "wasm32")]
    resize_timer_scheduled: bool,

    #[cfg(feature = "accessibility")]
    /// Accessibility adapter for `accesskit`.
    pub accessibility: AccessibilityState,

    // Calling request_redraw within a WindowEvent doesn't work on iOS. So on iOS we track the
    // state with a boolean and call request_redraw in about_to_wait
    //
    // See https://github.com/rust-windowing/winit/issues/3406
    #[cfg(target_os = "ios")]
    pub ios_request_redraw: std::cell::Cell<bool>,
}

impl<Rend: WindowRenderer> Drop for View<Rend> {
    fn drop(&mut self) {
        // Release the renderer's window surface before the window is dropped.
        // The renderer may be shared (e.g. provided as a context to user code),
        // in which case it can outlive the `View`. A GPU surface must not
        // outlive the window/display it is attached to: dropping it after the
        // event loop has shut down segfaults on Wayland.
        self.renderer.suspend();
    }
}

impl<Rend: WindowRenderer> View<Rend> {
    pub fn init(
        config: WindowConfig<Rend>,
        event_loop: &dyn ActiveEventLoop,
        proxy: &ApaceShellProxy,
    ) -> Self {
        // We create window as invisible and then later make window visible
        // after AccessKit has initialised to avoid AccessKit panics
        let is_visible = config.attributes.visible;
        // Capture the requested surface size before consuming `attributes`, so we can
        // seed the viewport on platforms (wingy-web) that report `surface_size() == 0×0`
        // until a layout pass fires.
        let requested_surface_size = config.attributes.surface_size;
        let attrs = config.attributes.with_visible(false);

        let wingy_window: Arc<dyn Window> = Arc::from(event_loop.create_window(attrs).unwrap());
        #[cfg(feature = "accessibility")]
        let accessibility = AccessibilityState::new(&*wingy_window, proxy.clone());

        if is_visible {
            wingy_window.set_visible(true);
        }

        // Create viewport
        let scale = wingy_window.scale_factor() as f32;
        let mut size = wingy_window.surface_size();
        if (size.width == 0 || size.height == 0)
            && let Some(requested) = requested_surface_size
        {
            size = requested.to_physical(scale as f64);
        }
        // On wasm, when the embedder didn't call `with_surface_size`, wingy-web's
        // initial `surface_size()` is 0×0 — its ResizeObserver hasn't fired yet.
        // Resuming the renderer at 0×0 trips a wgpu swapchain-size-0 error, so
        // seed from the canvas element's CSS layout box (host-stylesheet result).
        #[cfg(target_arch = "wasm32")]
        if size.width == 0 || size.height == 0 {
            use wingy::platform::web::WindowExtWeb;
            if let Some(canvas) = wingy_window.canvas() {
                let css_w = canvas.offset_width().max(0) as u32;
                let css_h = canvas.offset_height().max(0) as u32;
                if css_w > 0 && css_h > 0 {
                    size = wingy::dpi::LogicalSize::new(css_w, css_h).to_physical(scale as f64);
                }
            }
        }
        let safe_area_insets = get_safe_area_insets(&*wingy_window);
        let theme = wingy_window.theme().unwrap_or(Theme::Light);
        let color_scheme = theme_to_color_scheme(theme);
        let (viewport_width, viewport_height) = content_size(size, safe_area_insets);
        let viewport = Viewport::new(viewport_width, viewport_height, scale, color_scheme);

        // Create shell provider
        let shell_provider =
            ApaceShellProvider::new(wingy_window.clone(), proxy.clone(), config.doc.id());

        let mut doc = config.doc;
        let mut inner = doc.inner_mut();
        inner.set_viewport(viewport);
        inner.set_shell_provider(Arc::new(shell_provider));

        // If the document title is set prior to the window being created then it will
        // have been sent to a dummy ShellProvider and won't get picked up.
        // So we look for it here and set it if present.
        let title = inner.find_title_node().map(|node| node.text_content());
        if let Some(title) = title {
            wingy_window.set_title(&title);
        }

        drop(inner);

        Self {
            renderer: config.renderer,
            paint_cache: PaintCache::with_display_lists(),
            idle_paint: IdlePaint::default(),
            group_sink: config.group_sink,
            frame_profile: FrameProfile::default(),
            waker: None,
            animation_timer: None,
            keyboard_modifiers: Default::default(),
            proxy: proxy.clone(),
            window: wingy_window.clone(),
            doc,
            theme_override: None,
            buttons: MouseEventButtons::None,
            active_events: Arc::new(AtomicRefCell::new(Vec::new())),
            safe_area_insets,
            #[cfg(target_arch = "wasm32")]
            pending_resize: None,
            #[cfg(target_arch = "wasm32")]
            last_resize_at: None,
            #[cfg(target_arch = "wasm32")]
            resize_timer_scheduled: false,
            pointer_pos: Default::default(),
            is_visible: wingy_window.is_visible().unwrap_or(true),
            #[cfg(feature = "accessibility")]
            accessibility,

            #[cfg(target_os = "ios")]
            ios_request_redraw: std::cell::Cell::new(false),
        }
    }

    pub fn replace_document(&mut self, new_doc: Box<dyn Document>, retain_scroll_position: bool) {
        self.frame_profile.clear();
        self.paint_cache.clear();
        self.idle_paint = IdlePaint::default();
        let inner = self.doc.inner();
        let scroll = inner.viewport_scroll();
        let viewport = inner.viewport().clone();
        let shell_provider = inner.shell_provider.clone();
        drop(inner);

        self.doc = new_doc;

        let mut inner = self.doc.inner_mut();
        inner.set_viewport(viewport);
        inner.set_shell_provider(shell_provider);
        drop(inner);

        self.poll();
        self.request_redraw();

        if retain_scroll_position {
            self.doc.inner_mut().set_viewport_scroll(scroll);
        }
    }

    pub fn theme_override(&self) -> Option<Theme> {
        self.theme_override
    }

    pub fn current_theme(&self) -> Theme {
        color_scheme_to_theme(self.doc.inner().viewport().color_scheme)
    }

    pub fn set_theme_override(&mut self, theme: Option<Theme>) {
        self.theme_override = theme;
        let theme = theme.or(self.window.theme()).unwrap_or(Theme::Light);
        self.with_viewport(|v| v.color_scheme = theme_to_color_scheme(theme));
    }

    pub fn downcast_doc_mut<T: 'static>(&mut self) -> &mut T {
        (&mut *self.doc as &mut dyn Any)
            .downcast_mut::<T>()
            .unwrap()
    }

    pub fn current_animation_time(&mut self) -> f64 {
        match &self.animation_timer {
            Some(start) => Instant::now().duration_since(*start).as_secs_f64(),
            None => {
                self.animation_timer = Some(Instant::now());
                0.0
            }
        }
    }
}

impl<Rend: WindowRenderer> View<Rend> {
    /// Start resuming the renderer. Dispatches [`ApaceShellEvent::ResumeReady`]
    /// when initialization completes — synchronously on native, asynchronously
    /// on wasm32. The embedder must call [`complete_resume`](Self::complete_resume)
    /// in response.
    pub fn resume(&mut self) {
        self.idle_paint = IdlePaint::default();
        let window_id = self.window_id();
        let animation_time = self.current_animation_time();

        let (width, height) = {
            let mut inner = self.doc.inner_mut();
            inner.resolve(animation_time);
            inner.viewport().window_size
        };

        // The render surface covers the entire window, including the safe area
        let insets = self.safe_area_insets;
        let width = width + insets.left + insets.right;
        let height = height + insets.top + insets.bottom;

        let proxy = self.proxy.clone();
        self.renderer
            .resume(Arc::new(self.window.clone()), width, height, move || {
                proxy.send_event(ApaceShellEvent::ResumeReady { window_id });
            });
    }

    /// Finalize a previously-started resume. Should be called in response to a
    /// [`ApaceShellEvent::ResumeReady`] event. Paints the first frame and
    /// installs the doc poll waker. Returns `true` if the renderer is now active.
    pub fn complete_resume(&mut self) -> bool {
        if !self.renderer.complete_resume() {
            return false;
        }

        #[cfg(any(target_os = "android", target_os = "ios"))]
        self.refresh_safe_area();

        let window_id = self.window_id();

        // Resync the renderer to the current viewport. Resize/scale events that
        // arrived while the renderer was Pending were no-ops on the renderer
        // (its `set_size` only matches Active), so the surface created during
        // resume could be at a stale size by the time we get here.
        let animation_time = self.current_animation_time();
        let mut inner = self.doc.inner_mut();
        let mut timer = self.frame_profile.begin(true);
        inner.resolve(animation_time);
        if let Some(t) = &mut timer {
            t.resolved();
        }
        let (width, height) = inner.viewport().window_size;
        let scale = inner.viewport().scale_f64();
        let insets = self.safe_area_insets;

        #[cfg(feature = "custom-widget")]
        inner.can_create_surfaces(&mut self.renderer as _);

        // The render surface covers the entire window, including the safe area
        self.renderer.set_size(
            width + insets.left + insets.right,
            height + insets.top + insets.bottom,
        );

        self.renderer.render(|scene| {
            FrameTimer::record(&mut timer, || {
                self.paint_cache.paint_with_groups(
                    scene,
                    &mut inner,
                    scale,
                    width,
                    height,
                    insets.left,
                    insets.top,
                    self.group_sink,
                )
            })
        });

        self.frame_profile.finish(timer, self.paint_cache.stats());
        self.waker = Some(create_waker(&self.proxy, window_id));
        true
    }

    pub fn suspend(&mut self) {
        self.waker = None;
        self.frame_profile.clear();
        self.paint_cache.clear();
        self.idle_paint = IdlePaint::default();
        self.renderer.suspend();

        #[cfg(feature = "custom-widget")]
        self.doc.inner_mut().destroy_surfaces();
    }

    pub fn poll(&mut self) -> bool {
        let changed = self.poll_for_redraw();
        if changed {
            self.request_redraw();
        }
        changed
    }

    /// Poll immediately before a synchronous redraw. That draw consumes
    /// these changes, so they need no additional redraw request.
    pub fn poll_for_redraw(&mut self) -> bool {
        if let Some(waker) = &self.waker {
            let cx = std::task::Context::from_waker(waker);
            if self.doc.poll(Some(cx)) {
                #[cfg(feature = "accessibility")]
                {
                    let inner = self.doc.inner();
                    if inner.has_changes() {
                        self.accessibility.update_tree(&inner);
                    }
                }

                return true;
            }
        }

        false
    }

    pub fn request_redraw(&self) {
        if self.renderer.is_active() {
            self.window.request_redraw();
            #[cfg(target_os = "ios")]
            self.ios_request_redraw.set(true);
        }
    }

    /// Opt in to consuming validated display lists on this window.
    pub fn set_group_sink(&mut self, sink: apace_paint::WindowGroupSink<Rend>) {
        self.group_sink = Some(sink);
    }

    /// Restore ordinary PaintScene replay on subsequent frames.
    pub fn clear_group_sink(&mut self) {
        self.group_sink = None;
    }

    pub fn redraw(&mut self) {
        self.redraw_inner(None);
    }

    /// Drive an application tick. On identical resolved static inputs, let
    /// the renderer confirm it still holds the previous submitted frame.
    /// Use ordinary redraw for native exposure requests.
    pub fn redraw_with_reuse(&mut self, reuse: fn(&mut Rend) -> bool) {
        self.redraw_inner(Some(reuse));
    }

    fn redraw_inner(&mut self, reuse: Option<fn(&mut Rend) -> bool>) {
        #[cfg(target_os = "ios")]
        self.ios_request_redraw.set(false);
        #[cfg(any(target_os = "android", target_os = "ios"))]
        self.refresh_safe_area();
        let animation_time = self.current_animation_time();
        let is_visible = self.is_visible;

        let mut inner = self.doc.inner_mut();
        let mut timer = self.frame_profile.begin(false);
        inner.resolve(animation_time);
        if let Some(t) = &mut timer {
            t.resolved();
        }

        // Unregister resources (e.g. textures) from dropped custom widget nodes
        #[cfg(feature = "custom-widget")]
        for id in inner.take_pending_resource_deallocations() {
            self.renderer.unregister_resource(id);
        }

        let (width, height) = inner.viewport().window_size;
        let scale = inner.viewport().scale_f64();
        let is_animating = inner.is_animating();
        let is_blocked = inner.has_pending_critical_resources();
        let insets = self.safe_area_insets;

        let skip = if !is_blocked && is_visible && !is_animating && self.renderer.is_active() {
            if let Some(reuse) = reuse {
                self.idle_paint.matches(&inner, (insets.left, insets.top))
                    && reuse(&mut self.renderer)
            } else {
                self.idle_paint.record(&inner, (insets.left, insets.top));
                false
            }
        } else {
            self.idle_paint = IdlePaint::default();
            false
        };
        if !is_blocked && is_visible && !skip {
            self.renderer.render(|scene| {
                FrameTimer::record(&mut timer, || {
                    self.paint_cache.paint_with_groups(
                        scene,
                        &mut inner,
                        scale,
                        width,
                        height,
                        insets.left,
                        insets.top,
                        self.group_sink,
                    )
                })
            });
        }

        self.frame_profile.finish(timer, self.paint_cache.stats());
        drop(inner);

        if !is_blocked && is_visible && is_animating {
            self.request_redraw();
        }
    }

    pub fn pointer_coords(&self, position: PhysicalPosition<f64>) -> PointerCoords {
        let inner = self.doc.inner();
        let scale = inner.viewport().scale_f64();
        let LogicalPosition::<f32> {
            x: screen_x,
            y: screen_y,
        } = position.to_logical(scale);
        let viewport_scroll_offset = inner.viewport_scroll();
        let client_x = screen_x - (self.safe_area_insets.left as f64 / scale) as f32;
        let client_y = screen_y - (self.safe_area_insets.top as f64 / scale) as f32;
        let page_x = client_x + viewport_scroll_offset.x as f32;
        let page_y = client_y + viewport_scroll_offset.y as f32;

        PointerCoords {
            screen_x,
            screen_y,
            client_x,
            client_y,
            page_x,
            page_y,
        }
    }

    pub fn window_id(&self) -> WindowId {
        self.window.id()
    }

    /// Store `event` as an active pointer, replacing any existing entry with the
    /// same id. The stored event has an empty `active_pointers` list to avoid a
    /// reference cycle.
    fn set_active_pointer(&self, event: &ApacePointerEvent) {
        let mut stored = event.clone();
        stored.active_pointers = Default::default();

        let mut active = self.active_events.borrow_mut();
        if let Some(existing) = active.iter_mut().find(|e| e.id == stored.id) {
            *existing = stored;
        } else {
            active.push(stored);
        }
    }

    /// Update the stored position/state of an already-active pointer. Does
    /// nothing if the pointer is not currently active (e.g. a hovering pen).
    fn update_active_pointer(&self, event: &ApacePointerEvent) {
        let mut active = self.active_events.borrow_mut();
        if let Some(existing) = active.iter_mut().find(|e| e.id == event.id) {
            let mut stored = event.clone();
            stored.active_pointers = Default::default();
            *existing = stored;
        }
    }

    /// Remove an active pointer by id. Returns `true` if it was present.
    fn remove_active_pointer(&self, id: ApacePointerId) -> bool {
        let mut active = self.active_events.borrow_mut();
        let len_before = active.len();
        active.retain(|e| e.id != id);
        active.len() != len_before
    }

    #[inline]
    pub fn with_viewport(&mut self, cb: impl FnOnce(&mut Viewport)) {
        let mut inner = self.doc.inner_mut();
        let mut viewport = inner.viewport_mut();
        cb(&mut viewport);
        let (width, height) = viewport.window_size;
        drop(viewport);
        drop(inner);
        if width > 0 && height > 0 {
            let insets = self.safe_area_insets;
            self.renderer.set_size(
                width + insets.left + insets.right,
                height + insets.top + insets.bottom,
            );
            self.request_redraw();
        }
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn refresh_safe_area(&mut self) {
        // Wingy can request a redraw for a safe-area change without resizing the surface.
        let insets = get_safe_area_insets(&*self.window);
        if insets != self.safe_area_insets {
            self.safe_area_insets = insets;
            let size = self.window.surface_size();
            self.doc.inner_mut().viewport_mut().window_size = content_size(size, insets);
        }
    }

    #[cfg(feature = "accessibility")]
    pub fn build_accessibility_tree(&mut self) {
        let inner = self.doc.inner();
        self.accessibility.update_tree(&inner);
    }

    #[cfg(target_arch = "wasm32")]
    const RESIZE_DEBOUNCE_MS: u32 = 100;

    #[cfg(target_arch = "wasm32")]
    fn schedule_resize_settle_check(&mut self, delay_ms: u32) {
        use wasm_bindgen::JsCast;
        use wasm_bindgen::closure::Closure;

        let proxy = self.proxy.clone();
        let window_id = self.window_id();
        let cb = Closure::once_into_js(move || {
            proxy.send_event(ApaceShellEvent::ResizeSettleCheck { window_id });
        });
        if let Some(win) = web_sys::window() {
            let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(
                cb.unchecked_ref(),
                delay_ms as i32,
            );
            self.resize_timer_scheduled = true;
        }
    }

    /// Applies the pending resize iff motion has been quiet for the debounce
    /// window; otherwise re-arms the timer for the remaining time. Called
    /// when a previously scheduled timer fires.
    #[cfg(target_arch = "wasm32")]
    pub fn apply_pending_resize_if_settled(&mut self) {
        self.resize_timer_scheduled = false;
        let Some(last) = self.last_resize_at else {
            return;
        };
        let debounce = std::time::Duration::from_millis(Self::RESIZE_DEBOUNCE_MS as u64);
        let elapsed = web_time::Instant::now().saturating_duration_since(last);
        if elapsed < debounce {
            // Motion ongoing — wait out the rest of the window before re-checking.
            let remaining_ms = (debounce - elapsed).as_millis() as u32;
            self.schedule_resize_settle_check(remaining_ms);
            return;
        }
        let Some(size) = self.pending_resize.take() else {
            return;
        };
        self.last_resize_at = None;

        let insets = self.safe_area_insets;
        self.with_viewport(|v| v.window_size = content_size(size, insets));
        self.request_redraw();
    }

    #[cfg(target_os = "macos")]
    pub fn handle_apple_standard_keybinding(&mut self, command: &str) {
        use apace_traits::SmolStr;
        let event = UiEvent::AppleStandardKeybinding(SmolStr::new(command));
        self.doc.handle_ui_event(event);
    }

    pub fn handle_wingy_event(&mut self, event: WindowEvent) {
        // Update accessibility focus and window size state in response to a Wingy WindowEvent
        #[cfg(feature = "accessibility")]
        self.accessibility
            .process_window_event(&*self.window, &event);

        match event {
            WindowEvent::Destroyed => {}
            WindowEvent::ActivationTokenDone { .. } => {},
            WindowEvent::CloseRequested => {
                // Currently handled at the level above in application.rs
            }
            WindowEvent::RedrawRequested => {
                self.redraw();
            }
            WindowEvent::Moved(_) => {}
            WindowEvent::Occluded(is_occluded) => {
                self.is_visible = !is_occluded;
                if self.is_visible {
                    self.request_redraw();
                }
            },
            WindowEvent::SurfaceResized(physical_size) => {
                self.safe_area_insets = get_safe_area_insets(&*self.window);
                // On WASM, defer the apply: wgpu's surface.configure clears the canvas,
                // so running it every frame flickers during a drag. The browser stretches
                // the stale backing store until the debounce timer settles.
                #[cfg(target_arch = "wasm32")]
                {
                    self.pending_resize = Some(physical_size);
                    self.last_resize_at = Some(web_time::Instant::now());
                    if !self.resize_timer_scheduled {
                        self.schedule_resize_settle_check(Self::RESIZE_DEBOUNCE_MS);
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let insets = self.safe_area_insets;
                    self.with_viewport(|v| v.window_size = content_size(physical_size, insets));
                    self.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.with_viewport(|v| v.set_hidpi_scale(scale_factor as f32));
                self.request_redraw();
            }
            WindowEvent::ThemeChanged(theme) => {
                let color_scheme = theme_to_color_scheme(self.theme_override.unwrap_or(theme));
                let mut inner = self.doc.inner_mut();
                inner.viewport_mut().color_scheme = color_scheme;
            }
            WindowEvent::Ime(ime_event) => {
                #[cfg(any(target_os = "ios", all(target_os = "android", feature = "android-game-activity")))]
                {
                    let provider = self.doc.inner().shell_provider.clone();
                    provider.invalidate_ime_context();
                }
                self.doc.handle_ui_event(UiEvent::Ime(wingy_ime_to_apace(ime_event)));
                self.request_redraw();
            },
            WindowEvent::ModifiersChanged(new_state) => {
                // Store new keyboard modifier (ctrl, shift, etc) state for later use
                self.keyboard_modifiers = new_state;
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(key_code) = event.physical_key && event.state.is_pressed() {
                        let ctrl = self.keyboard_modifiers.state().control_key();
                        let meta = self.keyboard_modifiers.state().meta_key();
                        let alt = self.keyboard_modifiers.state().alt_key();

                        // Ctrl/Super keyboard shortcuts
                        if ctrl | meta {
                            match key_code {
                                KeyCode::Equal => {
                                    self.doc.inner_mut().viewport_mut().zoom_by(0.1);
                                },
                                KeyCode::Minus => {
                                    self.doc.inner_mut().viewport_mut().zoom_by(-0.1);
                                },
                                KeyCode::Digit0 => {
                                    self.doc.inner_mut().viewport_mut().set_zoom(1.0);
                                }
                                _ => {}
                            };
                        }

                        // Alt keyboard shortcuts
                        if alt {
                            match key_code {
                                KeyCode::KeyD => {
                                    let mut inner = self.doc.inner_mut();
                                    inner.devtools_mut().toggle_show_layout();
                                    drop(inner);
                                    self.request_redraw();
                                }
                                KeyCode::KeyH => {
                                    let mut inner = self.doc.inner_mut();
                                    inner.devtools_mut().toggle_highlight_hover();
                                    drop(inner);
                                    self.request_redraw();
                                }
                                KeyCode::KeyT => self.doc.inner_mut().print_takia_tree(),
                                _ => {}
                            };
                        }

                }

                // Unmodified keypresses
                let key_event_data = wingy_key_event_to_apace(&event, self.keyboard_modifiers.state());
                let event = if event.state.is_pressed() {
                    UiEvent::KeyDown(key_event_data)
                } else {
                    UiEvent::KeyUp(key_event_data)
                };

                self.doc.handle_ui_event(event);
            }
            WindowEvent::PointerEntered { /*device_id*/.. } => {}
            WindowEvent::PointerLeft { position, primary, kind, .. } => {
                let id = pointer_kind_to_apace(&kind);

                // A `PointerLeft` for a non-mouse pointer that is still pressed
                // (i.e. we never saw a `PointerButton` with `Released` for it)
                // means the system cancelled tracking of this touch/pen. Emit a
                // pointercancel in that case. A mouse simply leaving the window,
                // or a touch that was already released, is not a cancellation.
                // Remove from the active list first so the cancelled pointer is
                // excluded from this event's `touches`. `remove_active_pointer`
                // reports whether the pointer was actually active.
                if id != ApacePointerId::Mouse && self.remove_active_pointer(id) {
                    let position = position.unwrap_or(self.pointer_pos);
                    self.pointer_pos = position;

                    // The pointer is no longer pressed.
                    self.buttons ^= MouseEventButton::Main.into();

                    let event = ApacePointerEvent {
                        id,
                        is_primary: primary,
                        coords: self.pointer_coords(position),
                        button: MouseEventButton::Main,
                        buttons: self.buttons,
                        mods: wingy_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),
                        details: PointerDetails::default(),
                        element: Default::default(),
                        active_pointers: Arc::clone(&self.active_events),
                    };

                    self.doc.handle_ui_event(UiEvent::PointerCancel(event));
                }

                // The pointer left the window: end hover
                let position = position.unwrap_or(self.pointer_pos);
                let event = ApacePointerEvent {
                    id,
                    is_primary: primary,
                    coords: self.pointer_coords(position),
                    button: Default::default(),
                    buttons: self.buttons,
                    mods: wingy_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),
                    details: PointerDetails::default(),
                    element: Default::default(),
                    active_pointers: Arc::clone(&self.active_events),
                };

                self.doc.handle_ui_event(UiEvent::PointerLeave(event));
                self.request_redraw();
            }
            WindowEvent::PointerMoved { position, source, primary, .. } => {
                self.pointer_pos = position;
                let id = pointer_source_to_apace(&source);
                let event = ApacePointerEvent {
                    id,
                    is_primary: primary,
                    coords: self.pointer_coords(position),
                    button: Default::default(),
                    buttons: self.buttons,
                    mods: wingy_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),
                    details: pointer_source_to_apace_details(&source),
                    element: Default::default(),
                    active_pointers: Arc::clone(&self.active_events),
                };
                // Keep multi-touch positions current (no-op for non-active pointers).
                if id != ApacePointerId::Mouse {
                    self.update_active_pointer(&event);
                }
                self.doc.handle_ui_event(UiEvent::PointerMove(event));
            }
            WindowEvent::PointerButton { button, state, primary, position, .. } => {
                let id = button_source_to_apace(&button);
                let coords = self.pointer_coords(position);
                self.pointer_pos = position;
                let button = match &button {
                    ButtonSource::Mouse(mouse_button) => match mouse_button {
                        MouseButton::Left => MouseEventButton::Main,
                        MouseButton::Right => MouseEventButton::Secondary,
                        MouseButton::Middle => MouseEventButton::Auxiliary,
                        // TODO: handle other button types
                        _ => MouseEventButton::Auxiliary,
                    }
                    _ => MouseEventButton::Main,
                };

                match state {
                    ElementState::Pressed => self.buttons |= button.into(),
                    ElementState::Released => self.buttons ^= button.into(),
                }

                let pointer_event = ApacePointerEvent {
                    id,
                    is_primary: primary,
                    coords,
                    button,
                    buttons: self.buttons,
                    mods: wingy_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),

                    // TODO: details for pointer up/down events
                    details: PointerDetails::default(),
                    element: Default::default(),
                    active_pointers: Arc::clone(&self.active_events),
                };

                // Maintain the list of active (pressed) non-mouse pointers. A
                // press adds the pointer *before* dispatch (so touchstart's
                // `touches` includes it). A release is handled after the
                // synthetic move below so the move still sees it, but before the
                // pointerup so touchend's `touches` excludes it.
                if id != ApacePointerId::Mouse && state == ElementState::Pressed {
                    self.set_active_pointer(&pointer_event);
                }

                // Touch input doesn't emit a `PointerMoved` before the button
                // event the way a mouse does, so synthesise a move to update the
                // hover/hit position to the touch location.
                if id != ApacePointerId::Mouse {
                    let event = ApacePointerEvent {
                        id,
                        is_primary: primary,
                        coords,
                        button: Default::default(),
                        buttons: self.buttons,
                        mods: wingy_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),
                        details: PointerDetails::default(),
                        element: Default::default(),
                        active_pointers: Arc::clone(&self.active_events),
                    };
                    self.doc.handle_ui_event(UiEvent::PointerMove(event));
                }

                if id != ApacePointerId::Mouse && state == ElementState::Released {
                    self.remove_active_pointer(id);
                }

                let event = pointer_event;

                let event = match state {
                    ElementState::Pressed => UiEvent::PointerDown(event),
                    ElementState::Released => UiEvent::PointerUp(event),
                };

                self.doc.handle_ui_event(event);
                self.request_redraw();
            }
            WindowEvent::MouseWheel { delta, phase, source, .. } => {
                let apace_delta = match delta {
                    wingy::event::MouseScrollDelta::LineDelta(x, y) => ApaceWheelDelta::Lines(x as f64, y as f64),
                    wingy::event::MouseScrollDelta::PixelDelta(pos) => ApaceWheelDelta::Pixels(pos.x, pos.y),
                    _ =>  {
                        #[cfg(feature = "tracing")]
                        tracing::error!("unsupported MouseScrollDelta variant: {delta:?}");
                        ApaceWheelDelta::Pixels(0., 0.)
                    }
                };

                let event = ApaceWheelEvent {
                    delta: apace_delta,
                    phase: match phase {
                        wingy::event::TouchPhase::Started => ApaceWheelPhase::Started,
                        wingy::event::TouchPhase::Moved => ApaceWheelPhase::Moved,
                        wingy::event::TouchPhase::Ended => ApaceWheelPhase::Ended,
                        wingy::event::TouchPhase::Cancelled => ApaceWheelPhase::Cancelled,
                    },
                    source: match source {
                        wingy::event::ScrollSource::Wheel => ApaceWheelSource::Wheel,
                        wingy::event::ScrollSource::Finger => ApaceWheelSource::Finger,
                        wingy::event::ScrollSource::Momentum => ApaceWheelSource::Momentum,
                        _ => ApaceWheelSource::Unknown,
                    },
                    coords: self.pointer_coords(self.pointer_pos),
                    buttons: self.buttons,
                    mods: wingy_modifiers_to_kbt_modifiers(self.keyboard_modifiers.state()),
                    element: Default::default()
                };

                self.doc.handle_ui_event(UiEvent::Wheel(event));
            }
            WindowEvent::Focused(_) => {}
            WindowEvent::TouchpadPressure { .. } => {}
            WindowEvent::PinchGesture { .. } => {},
            WindowEvent::PanGesture { .. } => {},
            WindowEvent::DoubleTapGesture { .. } => {},
            WindowEvent::RotationGesture { .. } => {},
            WindowEvent::DragEntered { .. } => {},
            WindowEvent::DragDropped { .. } => {},
            WindowEvent::DragLeft { .. } => {},
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_stamp_rechecks_external_inputs_and_forgets_overlays() {
        let mut doc = apace_dom::BaseDocument::new(Default::default());
        let mut idle = IdlePaint::default();
        assert!(!idle.matches(&doc, (0, 0)));
        assert!(idle.matches(&doc, (0, 0)));
        assert!(!idle.matches(&doc, (1, 0)));
        doc.set_viewport_scroll(apace_dom::Point { x: 0., y: 8. });
        assert!(!idle.matches(&doc, (1, 0)));
        assert!(idle.matches(&doc, (1, 0)));
        doc.viewport_mut().window_size = (702, 580);
        assert!(!idle.matches(&doc, (1, 0)));
        doc.devtools_mut().show_layout = true;
        assert!(!idle.matches(&doc, (1, 0)));
        doc.devtools_mut().show_layout = false;
        assert!(!idle.matches(&doc, (1, 0)));
        assert!(idle.matches(&doc, (1, 0)));
        let another = apace_dom::BaseDocument::new(Default::default());
        assert!(!idle.matches(&another, (1, 0)));
    }

    #[test]
    fn idle_stamp_primed_by_ordinary_redraw_reuses_first_tick() {
        let mut doc = apace_dom::BaseDocument::new(Default::default());
        let mut idle = IdlePaint::default();
        idle.record(&doc, (0, 0));
        assert!(idle.matches(&doc, (0, 0)));
        doc.devtools_mut().show_layout = true;
        idle.record(&doc, (0, 0));
        doc.devtools_mut().show_layout = false;
        assert!(!idle.matches(&doc, (0, 0)));
        assert!(idle.matches(&doc, (0, 0)));
    }

    #[test]
    fn content_size_subtracts_safe_area() {
        let size = PhysicalSize::new(1080, 2400);
        let insets = PhysicalInsets::new(136, 0, 63, 0);
        assert_eq!(content_size(size, insets), (1080, 2201));
    }

    #[test]
    fn content_size_saturates_when_insets_exceed_surface() {
        // A surface can briefly be smaller than stale insets (e.g. mid-rotation).
        let size = PhysicalSize::new(100, 50);
        let insets = PhysicalInsets::new(40, 80, 40, 80);
        assert_eq!(content_size(size, insets), (0, 0));
    }
}
