use crate::{
    Control,
    event_loop::popup::{self, PopupManager},
    handlers::{
        activation::IcedRequestData,
        ext_background_effect,
        overlap::{OverlapNotificationV1, OverlapNotifyV1},
        panel_applet::PanelAppletV1,
        shell::corner_radius::CornerRadiusWrapper,
        text_input::{Preedit, TextInputManager},
    },
    platform_specific::{
        Event,
        wayland::{
            handlers::{
                wp_fractional_scaling::FractionalScalingManager,
                wp_viewporter::ViewporterState,
            },
            sctk_event::{LayerSurfaceEventVariant, SctkEvent},
        },
    },
    sctk_event::KeyboardEventVariant,
    subsurface_widget::SubsurfaceState,
    wayland::SubsurfaceInstance,
};
use iced_futures::{
    core::{Rectangle, Size},
    futures::channel::{mpsc, oneshot},
};
use raw_window_handle::HasWindowHandle;
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    convert::Infallible,
    fmt::Debug,
    sync::{Arc, Mutex, Weak, atomic::AtomicU32},
    time::Duration,
};
use wayland_backend::client::ObjectId;
use winit::{
    dpi::{LogicalPosition, LogicalSize},
    platform::wayland::WindowExtWayland,
};

use cctk::{
    cosmic_protocols::{
        corner_radius::v1::client::cosmic_corner_radius_manager_v1::CosmicCornerRadiusManagerV1,
        overlap_notify::v1::client::zcosmic_overlap_notification_v1::ZcosmicOverlapNotificationV1,
        session_lock_layer::v1::client::cosmic_session_lock_layer_manager_v1::CosmicSessionLockLayerManagerV1,
    },
    sctk::{
        activation::{ActivationState, RequestData},
        compositor::CompositorState,
        error::GlobalError,
        output::OutputState,
        reexports::{
            calloop::{LoopHandle, timer::TimeoutAction},
            client::{
                Connection, Proxy, QueueHandle, delegate_noop,
                protocol::{
                    wl_keyboard::WlKeyboard,
                    wl_output::WlOutput,
                    wl_region::WlRegion,
                    wl_seat::WlSeat,
                    wl_subsurface::WlSubsurface,
                    wl_surface::{self, WlSurface},
                    wl_touch::WlTouch,
                },
            },
            protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        },
        registry::RegistryState,
        seat::{
            SeatState,
            keyboard::{KeyEvent, Modifiers},
            pointer::{CursorIcon, PointerData, ThemedPointer},
            touch::TouchData,
        },
        session_lock::{
            SessionLock, SessionLockState, SessionLockSurface,
            SessionLockSurfaceConfigure,
        },
        shell::{
            WaylandSurface,
            wlr_layer::{
                Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface,
                LayerSurfaceConfigure, SurfaceKind,
            },
            xdg::{XdgPositioner, XdgShell, popup::Popup},
        },
        shm::{Shm, multi::MultiPool},
    },
    toplevel_info::ToplevelInfoState,
    toplevel_management::ToplevelManagerState,
};
use iced_runtime::{
    core::{self, Point, touch},
    keyboard::key::Named::Settings,
    platform_specific::{
        self,
        wayland::{
            Action, CornerRadius,
            layer_surface::{IcedMargin, IcedOutput, SctkLayerSurfaceSettings},
            popup::SctkPopupSettings,
            subsurface::{self, SctkSubsurfaceSettings},
        },
    },
};
use wayland_protocols::{
    ext::background_effect::v1::client::{
        ext_background_effect_manager_v1,
        ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
    },
    wp::{
        fractional_scale::v1::client::wp_fractional_scale_v1::WpFractionalScaleV1,
        keyboard_shortcuts_inhibit::zv1::client::{
            zwp_keyboard_shortcuts_inhibit_manager_v1,
            zwp_keyboard_shortcuts_inhibitor_v1,
        },
        pointer_warp::v1::client::wp_pointer_warp_v1::WpPointerWarpV1,
        text_input::zv3::client::zwp_text_input_v3::ZwpTextInputV3,
        viewporter::client::wp_viewport::WpViewport,
    },
    xdg::shell::client::{xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel},
};

pub static TOKEN_CTR: AtomicU32 = AtomicU32::new(0);

/// The requested cursor for a surface
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct CursorRequest {
    pub(crate) icon: Option<CursorIcon>,
    pub(crate) hidden: bool,
}

#[derive(Debug)]
pub(crate) struct SctkSeat {
    pub(crate) seat: WlSeat,
    pub(crate) kbd: Option<WlKeyboard>,
    pub(crate) kbd_focus: Option<WlSurface>,
    pub(crate) last_kbd_press: Option<(KeyEvent, u32)>,
    pub(crate) ptr: Option<ThemedPointer>,
    pub(crate) ptr_focus: Option<WlSurface>,
    pub(crate) last_ptr_press: Option<(u32, u32, u32)>, // (time, button, serial)
    pub(crate) last_ptr_enter: Option<u32>,
    pub(crate) touch: Option<WlTouch>,
    pub(crate) last_touch_down: Option<(u32, i32, u32)>, // (time, point, serial)
    pub(crate) _modifiers: Modifiers,
    // Cursor icon currently set (by CSDs, or application)
    pub(crate) active_icon: Option<CursorIcon>,
    // Cursor icon set by application
    pub(crate) icon: Option<CursorIcon>,
    // Application asked for cursor to hide
    pub(crate) hidden: bool,
}

impl SctkSeat {
    pub(crate) fn set_cursor(&mut self, conn: &Connection, icon: CursorIcon) {
        if let Some(ptr) = self.ptr.as_ref() {
            _ = ptr.set_cursor(conn, icon);
            self.active_icon = Some(icon);
        }
    }

    /// Is the pointer currently over `surface`.
    pub(crate) fn is_over(&self, surface: &ObjectId) -> bool {
        self.ptr_focus.as_ref().is_some_and(|s| &s.id() == surface)
    }

    /// Set cursor visibility over this surfaces.
    pub(crate) fn set_cursor_visible(
        &mut self,
        conn: &Connection,
        visible: bool,
    ) {
        let Some(ptr) = self.ptr.as_ref() else {
            return;
        };

        self.hidden = !visible;

        if visible {
            let icon = self.icon.unwrap_or(CursorIcon::Default);
            _ = ptr.set_cursor(conn, icon);
            self.active_icon = Some(icon);
        } else {
            // Ignoring the error
            // It only fails when the pointer is not on our surface (due to serial error)
            _ = ptr.hide_cursor();
            self.active_icon = None;
        }
    }
}

#[derive(Debug, Clone)]
pub struct SctkLayerSurface {
    pub(crate) id: core::window::Id,
    pub(crate) surface: LayerSurface,
    pub(crate) current_size: Option<LogicalSize<u32>>,
    pub(crate) layer: Layer,
    pub(crate) anchor: Anchor,
    pub(crate) keyboard_interactivity: KeyboardInteractivity,
    pub(crate) margin: IcedMargin,
    pub(crate) exclusive_zone: i32,
    pub(crate) last_configure: Option<LayerSurfaceConfigure>,
    pub(crate) _pending_requests:
        Vec<platform_specific::wayland::layer_surface::Action>,
    pub(crate) wp_fractional_scale: Option<WpFractionalScaleV1>,
    pub(crate) common: Arc<Mutex<Common>>,
}

impl SctkLayerSurface {
    pub(crate) fn set_size(&mut self, w: Option<u32>, h: Option<u32>) {
        let mut common = self.common.lock().unwrap();
        common.requested_size = (w, h);

        let (w, h) = (w.unwrap_or_default(), h.unwrap_or_default());
        self.surface.set_size(w, h);
    }

    pub(crate) fn update_viewport(&mut self, w: u32, h: u32) {
        let common = self.common.lock().unwrap();
        self.current_size = Some(LogicalSize::new(w, h));
        if let Some(viewport) = common.wp_viewport.as_ref() {
            // Set inner size without the borders.
            viewport.set_destination(w as i32, h as i32);
        }
    }
}

#[derive(Debug, Clone)]
pub enum PopupParent {
    LayerSurface(WlSurface),
    Window(WlSurface),
    Popup(WlSurface),
}

impl PopupParent {
    pub fn wl_surface(&self) -> &WlSurface {
        match self {
            PopupParent::LayerSurface(s)
            | PopupParent::Window(s)
            | PopupParent::Popup(s) => s,
        }
    }
}

#[derive(Debug, Clone)]
pub enum CommonSurface {
    Popup(Popup, Arc<XdgPositioner>),
    Layer(LayerSurface),
    Lock(SessionLockSurface),
    Subsurface {
        parent: WlSurface,
        wl_surface: WlSurface,
        wl_subsurface: WlSubsurface,
    },
}

impl CommonSurface {
    pub fn wl_surface(&self) -> &WlSurface {
        let wl_surface = match self {
            CommonSurface::Popup(popup, _) => popup.wl_surface(),
            CommonSurface::Layer(layer_surface) => layer_surface.wl_surface(),
            CommonSurface::Lock(session_lock_surface) => {
                session_lock_surface.wl_surface()
            }
            CommonSurface::Subsurface { wl_surface, .. } => wl_surface,
        };
        wl_surface
    }
}

#[derive(Debug, Clone)]
pub struct Common {
    pub(crate) fractional_scale: Option<f64>,
    pub(crate) has_focus: bool,
    pub(crate) ime_pos: LogicalPosition<u32>,
    pub(crate) ime_size: LogicalSize<u32>,
    pub(crate) size: LogicalSize<u32>,
    pub(crate) requested_size: (Option<u32>, Option<u32>),
    pub(crate) wp_viewport: Option<WpViewport>,
    pub(crate) corner_radius: Option<(
        Weak<CornerRadiusWrapper>,
        CornerRadius,
        Option<CornerRadius>,
    )>,
}

impl Default for Common {
    fn default() -> Self {
        Self {
            fractional_scale: Default::default(),
            has_focus: Default::default(),
            ime_pos: Default::default(),
            ime_size: Default::default(),
            size: LogicalSize::new(1, 1),
            requested_size: (None, None),
            wp_viewport: None,
            corner_radius: None,
        }
    }
}

impl From<LogicalSize<u32>> for Common {
    fn from(value: LogicalSize<u32>) -> Self {
        Common {
            size: value,
            ..Default::default()
        }
    }
}

impl Common {
    pub(crate) fn fit_corner_radius(&mut self) {
        let half = self.size.width.min(self.size.height) / 2;
        let Some((object, radius, sent)) = self.corner_radius.as_mut() else {
            return;
        };
        let fitted = CornerRadius {
            top_left: radius.top_left.min(half),
            top_right: radius.top_right.min(half),
            bottom_left: radius.bottom_left.min(half),
            bottom_right: radius.bottom_right.min(half),
        };
        if *sent == Some(fitted) {
            return;
        }
        match object.upgrade().as_deref() {
            Some(CornerRadiusWrapper::Xdg(object)) => object.set_radius(
                fitted.top_left,
                fitted.top_right,
                fitted.bottom_right,
                fitted.bottom_left,
            ),
            Some(CornerRadiusWrapper::Wlr(object)) => object.set_radius(
                fitted.top_left,
                fitted.top_right,
                fitted.bottom_right,
                fitted.bottom_left,
            ),
            None => return,
        }
        *sent = Some(fitted);
    }
}

#[derive(Debug)]
pub struct SctkLockSurface {
    pub(crate) id: core::window::Id,
    pub(crate) session_lock_surface: SessionLockSurface,
    pub(crate) last_configure: Option<SessionLockSurfaceConfigure>,
    pub(crate) wp_fractional_scale: Option<WpFractionalScaleV1>,
    pub(crate) common: Arc<Mutex<Common>>,
    pub(crate) output: WlOutput,
}
impl SctkLockSurface {
    pub(crate) fn update_viewport(&mut self, w: u32, h: u32) {
        let mut common = self.common.lock().unwrap();

        common.size = LogicalSize::new(w, h);
        if let Some(viewport) = common.wp_viewport.as_ref() {
            // Set inner size without the borders.
            viewport.set_destination(w as i32, h as i32);
        }
    }
}
#[derive(Debug)]
pub struct SctkSubsurface {
    pub(crate) common: Arc<Mutex<Common>>,
    pub(crate) steals_keyboard_focus: bool,
    pub(crate) id: core::window::Id,
    pub(crate) instance: SubsurfaceInstance,
    pub(crate) settings: SctkSubsurfaceSettings,
}

#[derive(Debug)]
pub struct SctkPopupData {
    pub(crate) id: core::window::Id,
    pub(crate) parent: PopupParent,
    pub(crate) parent_window: core::window::Id,
    pub(crate) toplevel: WlSurface,
    pub(crate) positioner: Arc<XdgPositioner>,
    pub(crate) grab: bool,
}

#[derive(Debug, Clone)]
pub struct SctkCornerRadius(Arc<CornerRadiusWrapper>);

pub struct SctkWindow {
    pub(crate) window: Arc<dyn winit::window::Window>,
    pub(crate) id: core::window::Id,
}

impl SctkWindow {
    pub fn wl_surface(&self, conn: &Connection) -> WlSurface {
        let window_handle = self.window.window_handle().unwrap();
        let ptr = {
            let raw_window_handle::RawWindowHandle::Wayland(h) =
                window_handle.as_raw()
            else {
                panic!("Invalid window handle");
            };
            h.surface
        };
        let id = unsafe {
            ObjectId::from_ptr(WlSurface::interface(), ptr.as_ptr().cast())
        }
        .unwrap();
        WlSurface::from_id(conn, id).unwrap()
    }

    pub fn xdg_surface(&self, conn: &Connection) -> XdgSurface {
        let window_handle = self.window.xdg_surface_handle().unwrap();
        let ptr = {
            let h = window_handle
                .xdg_surface_handle()
                .expect("Invalid window handle");
            h.as_raw()
        };
        let id = unsafe {
            ObjectId::from_ptr(XdgSurface::interface(), ptr.as_ptr().cast())
        }
        .unwrap();
        XdgSurface::from_id(conn, id).unwrap()
    }

    pub fn xdg_toplevel(&self, conn: &Connection) -> XdgToplevel {
        let window_handle = self.window.xdg_toplevel().unwrap();

        let id = unsafe {
            ObjectId::from_ptr(
                XdgToplevel::interface(),
                window_handle.as_ptr().cast(),
            )
        }
        .unwrap();
        XdgToplevel::from_id(conn, id).unwrap()
    }
}

pub(crate) enum FrameStatus {
    /// Received frame, but redraw wasn't requested
    Received,
    /// Requested redraw, but frame wasn't received
    RequestedRedraw,
    /// Ready for requested redraw
    Ready,
}

/// Wrapper to carry sctk state.
pub struct SctkState {
    pub(crate) connection: Connection,

    /// the cursor wl_surface
    pub(crate) _cursor_surface: Option<wl_surface::WlSurface>,
    /// a memory pool
    pub(crate) _multipool: Option<MultiPool<WlSurface>>,

    /// all notification objects
    pub(crate) overlap_notifications:
        HashMap<ObjectId, ZcosmicOverlapNotificationV1>,

    /// all present outputs
    pub(crate) outputs: Vec<WlOutput>,
    // though (for now) only one seat will be active in an iced application at a time, all ought to be tracked
    // Active seat is the first seat in the list
    pub(crate) seats: Vec<SctkSeat>,
    // Windows / Surfaces
    /// Window list containing all SCTK windows. Since those windows aren't allowed
    /// to be sent to other threads, they live on the event loop's thread
    /// and requests from winit's windows are being forwarded to them either via
    /// `WindowUpdate` or buffer on the associated with it `WindowHandle`.
    pub(crate) windows: Vec<SctkWindow>,
    pub(crate) layer_surfaces: Vec<SctkLayerSurface>,
    pub(crate) popmgr: PopupManager,
    pub(crate) subsurfaces: Vec<SctkSubsurface>,
    pub(crate) lock_surfaces: Vec<SctkLockSurface>,
    pub(crate) blur_surfaces: HashMap<core::window::Id, ExtBackgroundEffectSurfaceV1>,
    pub(crate) corner_radii: HashMap<core::window::Id, (SctkCornerRadius, Option<CornerRadius>)>,
    pub(crate) touch_points: HashMap<touch::Finger, (WlSurface, Point)>,
    /// List of layer surfaces whose keyboard leave was ignored because focus moved
    /// to one of their own grabbing popups. Their next enter is swallowed too.
    pub(crate) kbd_leave_to_own_popup: HashSet<ObjectId>,

    /// Window updates, which are coming from SCTK or the compositor, which require
    /// calling back to the sctk's downstream. They are handled right in the event loop,
    /// unlike the ones coming from buffers on the `WindowHandle`'s.
    pub compositor_updates: Vec<SctkEvent>,

    /// A sink for window and device events that is being filled during dispatching
    /// event loop and forwarded downstream afterwards.
    pub(crate) sctk_events: Vec<SctkEvent>,
    /// Set when an event loop pass did work (Wayland events or actions); gates
    /// `Control::AboutToWait` so idle wakeups don't grow the unbounded channel.
    pub(crate) about_to_wait_needed: bool,
    pub(crate) frame_status: HashMap<ObjectId, FrameStatus>,

    /// Send events to winit
    pub(crate) events_sender: mpsc::UnboundedSender<Control>,
    pub(crate) proxy: winit::event_loop::EventLoopProxy,

    // handles
    pub(crate) queue_handle: QueueHandle<Self>,
    pub(crate) loop_handle: LoopHandle<'static, Self>,

    // sctk state objects
    /// Viewporter state on the given window.
    pub viewporter_state: Option<ViewporterState>,
    pub(crate) fractional_scaling_manager: Option<FractionalScalingManager>,
    pub(crate) registry_state: RegistryState,
    pub(crate) seat_state: SeatState,
    pub(crate) output_state: OutputState,
    pub(crate) compositor_state: CompositorState,
    pub(crate) shm_state: Shm,
    pub(crate) xdg_shell_state: XdgShell,
    pub(crate) layer_shell: Option<LayerShell>,
    pub(crate) activation_state: Option<ActivationState>,
    pub(crate) pointer_warp_manager: Option<
        wayland_protocols::wp::pointer_warp::v1::client::wp_pointer_warp_v1::WpPointerWarpV1,
    >,
    pub(crate) session_lock_state: SessionLockState,
    pub(crate) session_lock: Option<SessionLock>,
    pub(crate) id_map: HashMap<ObjectId, core::window::Id>,
    pub(crate) cursor_requests: HashMap<ObjectId, CursorRequest>,
    pub(crate) to_commit: HashMap<core::window::Id, WlSurface>,
    pub(crate) destroyed: HashSet<core::window::Id>,
    pub(crate) pending_popup: Option<(SctkPopupSettings, usize)>,
    pub(crate) overlap_notify: Option<OverlapNotifyV1>,
    pub(crate) panel_applet: Option<PanelAppletV1>,
    pub(crate) toplevel_info: Option<ToplevelInfoState>,
    pub(crate) toplevel_manager: Option<ToplevelManagerState>,
    pub(crate) subsurface_state: Option<SubsurfaceState>,
    pub(crate) ext_background_effect_manager: Option<ext_background_effect::ExtBackgroundEffectManager>,
    pub(crate) cosmic_session_lock_layer_manager: Option<CosmicSessionLockLayerManagerV1>,

    pub(crate) activation_token_ctr: u32,
    pub(crate) token_senders: HashMap<u32, oneshot::Sender<Option<String>>>,

    pub(crate) inhibitor: Option<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1>,
    pub(crate) inhibited: bool,
    pub(crate) inhibitor_manager: Option<zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1>,

    pub(crate) corner_radius_manager: Option<CosmicCornerRadiusManagerV1>,
    pub(crate) pending_corner_radius: HashMap<core::window::Id, CornerRadius>,
    pub(crate) pending_blur: HashMap<core::window::Id, Vec<Rectangle>>,

    pub(crate) text_input_manager: Option<TextInputManager>,
    pub(crate) text_input: Option<Arc<ZwpTextInputV3>>,
    pub(crate) preedit: Option<Preedit>,
    pub(crate) pending_delete: Option<(usize, usize)>,
    pub(crate) pending_commit: Option<String>,
}

/// An error that occurred while running an application.
#[derive(Debug, thiserror::Error)]
pub enum PopupCreationError {
    /// The requested ID already exists.
    #[error("The requested ID already exists")]
    AlreadyExists,

    /// Positioner creation failed
    #[error("Positioner creation failed")]
    PositionerCreationFailed(GlobalError),

    /// The specified parent is missing
    #[error("The specified parent is missing")]
    ParentMissing,

    /// The specified size is missing
    #[error("The specified size is missing")]
    SizeMissing,

    /// Popup creation failed
    #[error("Popup creation failed")]
    PopupCreationFailed(GlobalError),
}

/// An error that occurred while running an application.
#[derive(Debug, thiserror::Error)]
pub enum LayerSurfaceCreationError {
    /// The requested ID already exists.
    #[error("The requested ID already exists")]
    AlreadyExists,

    /// Layer shell is not supported by the compositor
    #[error("Layer shell is not supported by the compositor")]
    LayerShellNotSupported,

    /// WlSurface creation failed
    #[error("WlSurface creation failed")]
    WlSurfaceCreationFailed(GlobalError),

    /// LayerSurface creation failed
    #[error("Layer Surface creation failed")]
    LayerSurfaceCreationFailed(GlobalError),
}

/// An error that occurred while running an application.
#[derive(Debug, thiserror::Error)]
pub enum SubsurfaceCreationError {
    /// The requested ID already exists.
    #[error("The requested ID already exists")]
    AlreadyExists,

    /// Subsurface creation failed
    #[error("Subsurface creation failed")]
    CreationFailed(GlobalError),

    /// The specified parent is missing
    #[error("The specified parent is missing")]
    ParentMissing,

    /// Subsurfaces are unsupported
    #[error("Subsurfaces are unsupported")]
    Unsupported,
}

pub(crate) fn receive_frame(
    frame_status: &mut HashMap<ObjectId, FrameStatus>,
    s: &WlSurface,
) {
    let e = frame_status.entry(s.id()).or_insert(FrameStatus::Received);
    if matches!(e, FrameStatus::RequestedRedraw) {
        *e = FrameStatus::Ready;
    }
}

impl SctkState {
    /// What a surface wants the pointer over it to be.
    pub(crate) fn record_cursor(
        &mut self,
        surface: ObjectId,
        amend: impl FnOnce(&mut CursorRequest),
    ) {
        self.cursor_requests
            .retain(|id, _| id == &surface || self.id_map.contains_key(id));
        amend(self.cursor_requests.entry(surface).or_default());
    }

    pub fn request_redraw(&mut self, surface: &WlSurface) {
        let e = self
            .frame_status
            .entry(surface.id())
            .or_insert(FrameStatus::RequestedRedraw);
        if matches!(e, FrameStatus::Received) {
            *e = FrameStatus::Ready;
        }
    }

    pub fn scale_factor_changed(
        &mut self,
        surface: &WlSurface,
        scale_factor: f64,
        legacy: bool,
    ) {
        let mut id = None;

        for subsurface in &self.subsurfaces {
            if subsurface.instance.wl_surface != *surface {
                continue;
            }
            id = Some(subsurface.id);
            if legacy && subsurface.instance.wp_fractional_scale.is_some() {
                return;
            }
            let mut common = subsurface.common.lock().unwrap();
            common.fractional_scale = Some(scale_factor);
            if legacy {
                subsurface
                    .instance
                    .wl_surface
                    .set_buffer_scale(scale_factor as _);
            }
        }

        if let Some(popup) = self.popmgr.popup(surface) {
            id = Some(popup.data.id);
            if legacy && popup.wp_fractional_scale.is_some() {
                return;
            }
            let mut common = popup.common.lock().unwrap();
            common.fractional_scale = Some(scale_factor);
            if legacy {
                popup.popup.wl_surface().set_buffer_scale(scale_factor as _);
            }
        }

        if let Some(layer_surface) = self
            .layer_surfaces
            .iter_mut()
            .find(|l| l.surface.wl_surface() == surface)
        {
            id = Some(layer_surface.id);
            if legacy && layer_surface.wp_fractional_scale.is_some() {
                return;
            }
            let mut common = layer_surface.common.lock().unwrap();
            common.fractional_scale = Some(scale_factor);
            if legacy {
                let _ = layer_surface
                    .surface
                    .wl_surface()
                    .set_buffer_scale(scale_factor as i32);
            }
        }

        if let Some(lock_surface) = self
            .lock_surfaces
            .iter_mut()
            .find(|l| l.session_lock_surface.wl_surface() == surface)
        {
            id = Some(lock_surface.id);
            if legacy && lock_surface.wp_fractional_scale.is_some() {
                return;
            }
            let mut common = lock_surface.common.lock().unwrap();
            common.fractional_scale = Some(scale_factor);
            if legacy {
                let _ = lock_surface
                    .session_lock_surface
                    .wl_surface()
                    .set_buffer_scale(scale_factor as i32);
            }
        }

        if let Some(id) = id {
            self.sctk_events.push(SctkEvent::SurfaceScaleFactorChanged(
                scale_factor,
                surface.clone(),
                id,
            ));
        }

        // TODO winit sets cursor size after handling the change for the window, so maybe that should be done as well.
    }

    /// Popups can only be attached to xdg or layer surfaces. So for subsurfaces, we return the
    /// parent, and adjust the offset.
    pub(crate) fn subsurface_popup_parent(
        &self,
        id: core::window::Id,
    ) -> Option<(WlSurface, (i32, i32))> {
        let mut sub = self.subsurfaces.iter().find(|s| s.id == id)?;
        let mut offset = (0, 0);
        // bounded by the number of subsurfaces so a corrupt chain cannot spin forever
        for _ in 0..=self.subsurfaces.len() {
            if let Some(b) = sub.instance.bounds {
                offset.0 += b.x as i32;
                offset.1 += b.y as i32;
            }
            let parent = &sub.instance.parent;
            match self
                .subsurfaces
                .iter()
                .find(|s| s.instance.wl_surface == *parent)
            {
                Some(s) => sub = s,
                None => return Some((parent.clone(), offset)),
            }
        }
        None
    }

    pub fn get_popup(
        &mut self,
        settings: SctkPopupSettings,
    ) -> Result<
        (
            core::window::Id,
            WlSurface,
            WlSurface,
            CommonSurface,
            Arc<Mutex<Common>>,
        ),
        PopupCreationError,
    > {
        if self.layer_surfaces.iter().any(|s| s.id == settings.id)
            || self.windows.iter().any(|w| w.id == settings.id)
            || self.popmgr.popup_id(settings.id).is_some()
            || self.subsurfaces.iter().any(|s| s.id == settings.id)
        {
            log::warn!(
                "Popup surface with id {:?} already exists",
                settings.id
            );
            return Err(PopupCreationError::AlreadyExists);
        }

        let (parent, toplevel) = if let Some(parent) =
            self.layer_surfaces.iter().find(|l| l.id == settings.parent)
        {
            (
                PopupParent::LayerSurface(parent.surface.wl_surface().clone()),
                parent.surface.wl_surface().clone(),
            )
        } else if let Some(parent) =
            self.windows.iter().find(|w| w.id == settings.parent)
        {
            (
                PopupParent::Window(parent.wl_surface(&self.connection)),
                parent.wl_surface(&self.connection),
            )
        } else if let Some(parent) = self.popmgr.popup_id(settings.parent) {
            (
                PopupParent::Popup(parent.popup.wl_surface().clone()),
                parent.data.toplevel.clone(),
            )
        } else if let Some((surface, _)) =
            self.subsurface_popup_parent(settings.parent)
        {
            if self
                .layer_surfaces
                .iter()
                .any(|l| *l.surface.wl_surface() == surface)
            {
                (PopupParent::LayerSurface(surface.clone()), surface)
            } else if self
                .windows
                .iter()
                .any(|w| w.wl_surface(&self.connection) == surface)
            {
                (PopupParent::Window(surface.clone()), surface)
            } else if let Some(p) = self.popmgr.popup(&surface) {
                (PopupParent::Popup(surface), p.data.toplevel.clone())
            } else {
                // e.g. a session lock surface, which cannot parent xdg popups
                return Err(PopupCreationError::ParentMissing);
            }
        } else {
            return Err(PopupCreationError::ParentMissing);
        };

        let size = if settings.positioner.size.is_none() {
            log::info!("No configured popup size");
            (1, 1)
        } else {
            settings.positioner.size.unwrap()
        };

        let positioner = XdgPositioner::new(&self.xdg_shell_state)
            .map_err(PopupCreationError::PositionerCreationFailed)?;
        positioner.set_anchor(settings.positioner.anchor);
        positioner.set_anchor_rect(
            settings.positioner.anchor_rect.x,
            settings.positioner.anchor_rect.y,
            settings.positioner.anchor_rect.width,
            settings.positioner.anchor_rect.height,
        );
        if let Ok(constraint_adjustment) =
            settings.positioner.constraint_adjustment.try_into()
        {
            positioner.set_constraint_adjustment(constraint_adjustment);
        }
        positioner.set_gravity(settings.positioner.gravity);
        positioner.set_offset(
            settings.positioner.offset.0,
            settings.positioner.offset.1,
        );
        if positioner.version() >= 3 && settings.positioner.reactive {
            positioner.set_reactive();
        }

        positioner.set_size(size.0 as i32, size.1 as i32);

        let grab = settings.grab;

        let wl_surface =
            self.compositor_state.create_surface(&self.queue_handle);
        _ = self.id_map.insert(wl_surface.id(), settings.id.clone());
        if let Some(zone) = &settings.input_zone {
            let region = self
                .compositor_state
                .wl_compositor()
                .create_region(&self.queue_handle, ());
            for rect in zone {
                region.add(
                    rect.x.round() as i32,
                    rect.y.round() as i32,
                    rect.width.round() as i32,
                    rect.height.round() as i32,
                );
            }
            wl_surface.set_input_region(Some(&region));
        }
        let (toplevel, popup) = match &parent {
            PopupParent::LayerSurface(parent) => {
                let Some(parent_layer_surface) = self
                    .layer_surfaces
                    .iter()
                    .find(|w| w.surface.wl_surface() == parent)
                else {
                    return Err(PopupCreationError::ParentMissing);
                };
                let popup = Popup::from_surface(
                    None,
                    &positioner,
                    &self.queue_handle,
                    wl_surface.clone(),
                    &self.xdg_shell_state,
                )
                .map_err(PopupCreationError::PopupCreationFailed)?;
                parent_layer_surface.surface.get_popup(popup.xdg_popup());
                (parent_layer_surface.surface.wl_surface(), popup)
            }
            PopupParent::Window(parent) => {
                let Some(parent_window) = self
                    .windows
                    .iter()
                    .find(|w| &w.wl_surface(&self.connection) == parent)
                else {
                    return Err(PopupCreationError::ParentMissing);
                };

                (
                    &parent_window.wl_surface(&self.connection),
                    Popup::from_surface(
                        Some(&parent_window.xdg_surface(&self.connection)),
                        &positioner,
                        &self.queue_handle,
                        wl_surface.clone(),
                        &self.xdg_shell_state,
                    )
                    .map_err(PopupCreationError::PopupCreationFailed)?,
                )
            }
            PopupParent::Popup(parent) => {
                let Some(parent_xdg) =
                    self.popmgr.popup(parent).map(|p| p.popup.xdg_surface())
                else {
                    return Err(PopupCreationError::ParentMissing);
                };

                (
                    &toplevel,
                    Popup::from_surface(
                        Some(parent_xdg),
                        &positioner,
                        &self.queue_handle,
                        wl_surface.clone(),
                        &self.xdg_shell_state,
                    )
                    .map_err(PopupCreationError::PopupCreationFailed)?,
                )
            }
        };
        let toplevel = toplevel.clone();

        popup.xdg_surface().set_window_geometry(
            0,
            0,
            size.0 as i32,
            size.1 as i32,
        );

        if grab {
            if let Some(s) = self.seats.first() {
                let ptr_serial =
                    s.last_ptr_press.as_ref().map(|(_, _, serial)| *serial);
                if let Some(serial) = ptr_serial
                    .or_else(|| {
                        s.touch
                            .as_ref()
                            .and_then(|t| t.data::<TouchData>())
                            .and_then(|t| t.latest_down_serial())
                    })
                    .or_else(|| s.last_kbd_press.as_ref().map(|p| p.1))
                {
                    popup.xdg_popup().grab(&s.seat, serial);
                }
            } else {
                log::error!("Can't take grab on popup. Missing serial.");
            }
        }

        _ = wl_surface.frame(&self.queue_handle, wl_surface.clone());

        if let Some(old) = self.blur_surfaces.remove(&settings.id) {
            old.destroy();
        }
        _ = self.corner_radii.remove(&settings.id);

        if let Some(blur) = self.pending_blur.remove(&settings.id) {
            self.apply_blur(settings.id, Some(blur), &wl_surface);
        }

        let wp_viewport = self.viewporter_state.as_ref().map(|state| {
            let viewport =
                state.get_viewport(popup.wl_surface(), &self.queue_handle);
            viewport.set_destination(size.0 as i32, size.1 as i32);
            viewport
        });
        let wp_fractional_scale =
            self.fractional_scaling_manager.as_ref().map(|fsm| {
                fsm.fractional_scaling(popup.wl_surface(), &self.queue_handle)
            });
        let mut common: Common = LogicalSize::new(size.0, size.1).into();
        common.wp_viewport = wp_viewport;
        let common = Arc::new(Mutex::new(common));
        let positioner = Arc::new(positioner);

        self.popmgr.push(popup::SctkPopup {
            popup: popup.clone(),
            data: SctkPopupData {
                id: settings.id,
                parent: parent.clone(),
                parent_window: settings.parent,
                toplevel: toplevel.clone(),
                positioner: positioner.clone(),
                grab: settings.grab,
            },
            last_configure: None,
            _pending_requests: Default::default(),
            wp_fractional_scale,
            common: common.clone(),
            close_with_children: settings.close_with_children,
        });

        if let Some(corners) = self.pending_corner_radius.remove(&settings.id) {
            self.handle_action(Action::RoundedCorners(
                settings.id,
                Some(corners),
            ));
        }
        wl_surface.commit();
        Ok((
            settings.id,
            parent.wl_surface().clone(),
            toplevel.clone(),
            CommonSurface::Popup(popup.clone(), positioner.clone()),
            common,
        ))
    }

    pub fn get_layer_surface(
        &mut self,
        SctkLayerSurfaceSettings {
            id,
            layer,
            keyboard_interactivity,
            input_zone,
            anchor,
            output,
            namespace,
            margin,
            size,
            exclusive_zone,
            ..
        }: SctkLayerSurfaceSettings,
    ) -> Result<
        (core::window::Id, CommonSurface, Arc<Mutex<Common>>),
        LayerSurfaceCreationError,
    > {
        let wl_output = match output {
            IcedOutput::All => None, // TODO
            IcedOutput::Active => None,
            IcedOutput::Output(output) => Some(output),
        };

        if self.layer_surfaces.iter().any(|s| s.id == id)
            || self.windows.iter().any(|w| w.id == id)
            || self.popmgr.popup_id(id).is_some()
            || self.subsurfaces.iter().any(|s| s.id == id)
        {
            log::warn!("Layer surface with id {id:?} already exists");
            return Err(LayerSurfaceCreationError::AlreadyExists);
        }

        let layer_shell = self
            .layer_shell
            .as_ref()
            .ok_or(LayerSurfaceCreationError::LayerShellNotSupported)?;
        let wl_surface =
            self.compositor_state.create_surface(&self.queue_handle);
        _ = self.id_map.insert(wl_surface.id(), id.clone());
        let mut size = size.unwrap_or((None, None));
        if anchor.contains(Anchor::BOTTOM.union(Anchor::TOP)) {
            size.1 = None;
        } else {
            size.1 = Some(size.1.unwrap_or(1).max(1));
        }
        if anchor.contains(Anchor::LEFT.union(Anchor::RIGHT)) {
            size.0 = None;
        } else {
            size.0 = Some(size.0.unwrap_or(1).max(1));
        }
        let layer_surface = layer_shell.create_layer_surface(
            &self.queue_handle,
            wl_surface.clone(),
            layer,
            Some(namespace),
            wl_output.as_ref(),
        );
        layer_surface.set_anchor(anchor);
        layer_surface.set_keyboard_interactivity(keyboard_interactivity);
        layer_surface.set_margin(
            margin.top,
            margin.right,
            margin.bottom,
            margin.left,
        );
        layer_surface
            .set_size(size.0.unwrap_or_default(), size.1.unwrap_or_default());
        layer_surface.set_exclusive_zone(exclusive_zone);
        if let Some(zone) = &input_zone {
            let region = self
                .compositor_state
                .wl_compositor()
                .create_region(&self.queue_handle, ());
            for rect in zone {
                region.add(
                    rect.x.round() as i32,
                    rect.y.round() as i32,
                    rect.width.round() as i32,
                    rect.height.round() as i32,
                );
            }
            layer_surface.set_input_region(Some(&region));
            region.destroy();
        }

        if let Some(old) = self.blur_surfaces.remove(&id) {
            old.destroy();
        }
        _ = self.corner_radii.remove(&id);

        if let Some(blur) = self.pending_blur.remove(&id) {
            self.apply_blur(id, Some(blur), &wl_surface);
        }

        let wp_viewport = self.viewporter_state.as_ref().map(|state| {
            state.get_viewport(layer_surface.wl_surface(), &self.queue_handle)
        });
        let wp_fractional_scale =
            self.fractional_scaling_manager.as_ref().map(|fsm| {
                fsm.fractional_scaling(
                    layer_surface.wl_surface(),
                    &self.queue_handle,
                )
            });
        let mut common = Common::from(LogicalSize::new(
            size.0.unwrap_or(1),
            size.1.unwrap_or(1),
        ));
        common.requested_size = size;
        common.wp_viewport = wp_viewport;
        let common = Arc::new(Mutex::new(common));
        self.layer_surfaces.push(SctkLayerSurface {
            id,
            surface: layer_surface.clone(),
            current_size: None,
            layer,
            // builder needs to be refactored such that these fields are accessible
            anchor,
            keyboard_interactivity,
            margin,
            exclusive_zone,
            last_configure: None,
            _pending_requests: Vec::new(),
            wp_fractional_scale,
            common: common.clone(),
        });
        if let Some(corners) = self.pending_corner_radius.remove(&id) {
            _ = self.handle_action(Action::RoundedCorners(id, Some(corners)));
        }
        layer_surface.commit();
        Ok((id, CommonSurface::Layer(layer_surface), common))
    }
    pub fn get_lock_surface(
        &mut self,
        id: core::window::Id,
        output: &WlOutput,
    ) -> Option<(CommonSurface, Arc<Mutex<Common>>)> {
        if self.layer_surfaces.iter().any(|s| s.id == id)
            || self.windows.iter().any(|w| w.id == id)
            || self.popmgr.popup_id(id).is_some()
            || self.subsurfaces.iter().any(|s| s.id == id)
        {
            log::warn!("Lock surface with id {id:?} already exists");
            return None;
        }
        if let Some(lock) = self.session_lock.as_ref() {
            let wl_surface =
                self.compositor_state.create_surface(&self.queue_handle);
            _ = self.id_map.insert(wl_surface.id(), id.clone());
            let session_lock_surface = lock.create_lock_surface(
                wl_surface.clone(),
                output,
                &self.queue_handle,
            );
            let wp_viewport = self.viewporter_state.as_ref().map(|state| {
                let viewport =
                    state.get_viewport(&wl_surface, &self.queue_handle);
                viewport
            });
            let wp_fractional_scale =
                self.fractional_scaling_manager.as_ref().map(|fsm| {
                    fsm.fractional_scaling(&wl_surface, &self.queue_handle)
                });
            let mut common = Common::from(LogicalSize::new(1, 1));
            common.wp_viewport = wp_viewport;
            let common = Arc::new(Mutex::new(common));
            self.lock_surfaces.push(SctkLockSurface {
                id,
                session_lock_surface: session_lock_surface.clone(),
                last_configure: None,
                wp_fractional_scale,
                common: common.clone(),
                output: output.clone(),
            });
            Some((CommonSurface::Lock(session_lock_surface), common))
        } else {
            None
        }
    }

    pub(crate) fn handle_action(
        &mut self,
        action: iced_runtime::platform_specific::wayland::Action,
    ) -> Result<(), Infallible> {
        match action {
            Action::LayerSurface(action) => match action {
                        platform_specific::wayland::layer_surface::Action::LayerSurface {
                            builder,
                        } => {
                            let title = builder.namespace.clone();
                            if let Ok((id, surface, common)) = self.get_layer_surface(builder) {
                                // TODO Ashley: all surfaces should probably have an optional title for a11y if nothing else
                                let wl_surface = surface.wl_surface().clone();
                                send_event(&self.events_sender, &self.proxy,
                                    SctkEvent::LayerSurfaceEvent {
                                        variant: LayerSurfaceEventVariant::Created(self.queue_handle.clone(), surface, id, common, self.connection.display(), title),
                                        id: wl_surface.clone(),
                                    }
                                );
                            }
                        }
                        platform_specific::wayland::layer_surface::Action::Size {
                            id,
                            width,
                            height,
                        } => {
                            if let Some(layer_surface) = self.layer_surfaces.iter_mut().find(|l| l.id == id) {
                                layer_surface.set_size(width, height);
                                let wl_surface = layer_surface.surface.wl_surface();
                                receive_frame(&mut self.frame_status, &wl_surface);
                                if let Some(mut prev_configure) = layer_surface.last_configure.clone() {
                                    prev_configure.new_size = (width.unwrap_or(prev_configure.new_size.0), width.unwrap_or(prev_configure.new_size.1));
                                    _ = send_event(&self.events_sender, &self.proxy,
                                        SctkEvent::LayerSurfaceEvent { variant: LayerSurfaceEventVariant::Configure(prev_configure, wl_surface.clone(), false), id: wl_surface.clone()});
                                }
                            }
                        },
                        platform_specific::wayland::layer_surface::Action::Destroy(id) => {
                            if let Some(id) = self.layer_surfaces.iter().find_map(|l| if l.id == id {self.popmgr.popups().find_map(|p| (p.data.parent.wl_surface() == l.surface.wl_surface()).then(|| p.data.id))} else {None}).clone() {
                                _ = self.handle_action(Action::Popup(platform_specific::wayland::popup::Action::Destroy { id }));
                            }
                            if let Some(i) = self.layer_surfaces.iter().position(|l| l.id == id) {
                                let l = self.layer_surfaces.remove(i);
                                _ = self.kbd_leave_to_own_popup.remove(&l.surface.wl_surface().id());

                                if let Some(blurred) = self.blur_surfaces.remove(&l.id) {
                                    blurred.destroy();
                                }
                                _ = self.corner_radii.remove(&id);

                                let (removed, remaining): (Vec<_>, Vec<_>) =  self
                                    .subsurfaces
                                    .drain(..)
                                    .partition(|s| {
                                        s.instance.parent == *l.surface.wl_surface()
                                    });

                                self.subsurfaces = remaining;
                                for s in removed
                                {
                                    crate::subsurface_widget::remove_iced_subsurface(
                                        &s.instance.wl_surface,
                                    );
                                    send_event(&self.events_sender, &self.proxy,
                                        SctkEvent::SubsurfaceEvent( crate::sctk_event::SubsurfaceEventVariant::Destroyed(s.instance) )
                                    );
                                }

                                if let Some(destroyed) = self.id_map.remove(&l.surface.wl_surface().id()) {
                                    _ = self.destroyed.insert(destroyed);
                                }

                                send_event(&self.events_sender, &self.proxy, SctkEvent::LayerSurfaceEvent {
                                            variant: LayerSurfaceEventVariant::Done,
                                            id: l.surface.wl_surface().clone(),
                                    }
                                );
                            }
                        },
                        platform_specific::wayland::layer_surface::Action::Anchor { id, anchor } => {
                            if let Some(layer_surface) = self.layer_surfaces.iter_mut().find(|l| l.id == id) {
                                layer_surface.anchor = anchor;
                                layer_surface.surface.set_anchor(anchor);
                                _ = self.to_commit.insert(id, layer_surface.surface.wl_surface().clone());

                            }
                        }
                        platform_specific::wayland::layer_surface::Action::ExclusiveZone {
                            id,
                            exclusive_zone,
                        } => {
                            if let Some(layer_surface) = self.layer_surfaces.iter_mut().find(|l| l.id == id) {
                                layer_surface.exclusive_zone = exclusive_zone;
                                layer_surface.surface.set_exclusive_zone(exclusive_zone);
                                _ = self.to_commit.insert(id, layer_surface.surface.wl_surface().clone());
                            }
                        },
                        platform_specific::wayland::layer_surface::Action::Margin {
                            id,
                            margin,
                        } => {
                            if let Some(layer_surface) = self.layer_surfaces.iter_mut().find(|l| l.id == id) {
                                layer_surface.margin = margin;
                                layer_surface.surface.set_margin(margin.top, margin.right, margin.bottom, margin.left);
                                _ = self.to_commit.insert(id, layer_surface.surface.wl_surface().clone());
                            }
                        },
                        platform_specific::wayland::layer_surface::Action::KeyboardInteractivity { id, keyboard_interactivity } => {
                            if let Some(layer_surface) = self.layer_surfaces.iter_mut().find(|l| l.id == id) {
                                layer_surface.keyboard_interactivity = keyboard_interactivity;
                                layer_surface.surface.set_keyboard_interactivity(keyboard_interactivity);
                                _ = self.to_commit.insert(id, layer_surface.surface.wl_surface().clone());

                            }
                        },
                        platform_specific::wayland::layer_surface::Action::InputZone { id, zone } => {
                            if let Some(layer_surface) = self.layer_surfaces.iter_mut().find(|l| l.id == id) {
                                if let Some(zone) = &zone {
                                    let region = self
                                        .compositor_state
                                        .wl_compositor()
                                        .create_region(&self.queue_handle, ());
                                    for rect in zone {
                                        region.add(
                                            rect.x.round() as i32,
                                            rect.y.round() as i32,
                                            rect.width.round() as i32,
                                            rect.height.round() as i32,
                                        );
                                    }
                                    layer_surface.surface.set_input_region(Some(&region));
                                    region.destroy();
                                } else{
                                    layer_surface.surface.set_input_region(None);
                                }
                                _ = self.to_commit.insert(id, layer_surface.surface.wl_surface().clone());
                            }
                        }
                        platform_specific::wayland::layer_surface::Action::Layer { id, layer } => {
                            if let Some(layer_surface) = self.layer_surfaces.iter_mut().find(|l| l.id == id) {
                                layer_surface.layer = layer;
                                layer_surface.surface.set_layer(layer);
                                _ = self.to_commit.insert(id, layer_surface.surface.wl_surface().clone());

                            }
                        },
                        platform_specific::wayland::layer_surface::Action::Padding { id, padding } => {
                            // corner radius padding
                            if let Some((protocol_object, _)) = self.corner_radii.get_mut(&id) {
                                if let CornerRadiusWrapper::Wlr(protocol_object) = protocol_object.0.as_ref() {
                                    protocol_object.set_padding(padding.top, padding.right, padding.bottom, padding.left);
                                }
                            }
                        },
                        platform_specific::wayland::layer_surface::Action::ShowOnLock { id, value } => {
                            if let Some(layer_surface) = self.layer_surfaces.iter_mut().find(|l| l.id == id) {
                                if let SurfaceKind::Wlr(wlr) = layer_surface.surface.kind() {
                                    if let Some(manager) = &self.cosmic_session_lock_layer_manager {
                                        if value {
                                            manager.set_show_on_lock(wlr);
                                        } else {
                                            manager.unset_show_on_lock(wlr);
                                        }
                                        _ = self.to_commit.insert(id, layer_surface.surface.wl_surface().clone());
                                    }
                                }
                            }
                        }
                },
            Action::Popup(action) => {
                match action {
                    platform_specific::wayland::popup::Action::Popup { popup: mut settings } => {
                        // anchor rects from widgets inside a subsurface are in that subsurface's coordinates
                        if let Some((_, (dx, dy))) = self.subsurface_popup_parent(settings.parent) {
                            settings.positioner.anchor_rect.x += dx;
                            settings.positioner.anchor_rect.y += dy;
                        }
                        // first check existing popup
                        // if an existing popup with the same id exists, we just update the positioner.
                        if let Some((chain, existing)) = self.popmgr.popup_id(settings.id).and_then(|p|
                                (p.data.grab == settings.grab && self.popmgr.popups().any(|parent| parent.popup.wl_surface() == p.data.parent.wl_surface() && parent.data.id == settings.parent)
                                || self.windows.iter().any(|w| w.id == settings.parent && *p.data.parent.wl_surface() == w.wl_surface(&self.connection))
                                || self.layer_surfaces.iter().any(|l| l.id == settings.parent && p.data.parent.wl_surface() == l.surface.wl_surface())
                                || (p.data.parent_window == settings.parent && self.subsurfaces.iter().any(|s| s.id == settings.parent))).then(||
                            {
                                p.popup.wl_surface().clone()
                            })).and_then(|s| self.popmgr.chain_for_popup_mut(&s))
                        {
                            let existing = &mut chain[existing];
                            let size = if let Some(size) = settings.positioner.size {
                                size
                            } else {
                                let guard = existing.common.lock().unwrap();
                                (guard.size.width, guard.size.height)
                            };
                            let Ok(positioner) = XdgPositioner::new(&self.xdg_shell_state)
                                .map_err(PopupCreationError::PositionerCreationFailed) else {
                                    log::error!("Failed to create popup positioner");
                                    return Ok(());
                                };
                            positioner.set_anchor(settings.positioner.anchor);
                            positioner.set_anchor_rect(
                                settings.positioner.anchor_rect.x,
                                settings.positioner.anchor_rect.y,
                                settings.positioner.anchor_rect.width,
                                settings.positioner.anchor_rect.height,
                            );
                            if let Ok(constraint_adjustment) =
                                settings.positioner.constraint_adjustment.try_into()
                            {
                                positioner.set_constraint_adjustment(constraint_adjustment);
                            }
                            positioner.set_gravity(settings.positioner.gravity);
                            positioner.set_offset(
                                settings.positioner.offset.0,
                                settings.positioner.offset.1,
                            );
                            if settings.positioner.reactive {
                                positioner.set_reactive();
                            }
                            positioner.set_size(size.0 as i32, size.1 as i32);
                            existing.data.positioner = Arc::new(positioner);
                            existing.set_size(size.0, size.1, TOKEN_CTR.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
                            _ = send_event(&self.events_sender, &self.proxy,
                                SctkEvent::PopupEvent { variant: crate::sctk_event::PopupEventVariant::Size(size.0, size.1), toplevel_id: existing.data.parent.wl_surface().clone(), parent_id: existing.data.parent.wl_surface().clone(), id: existing.popup.wl_surface().clone(), parent_window: existing.data.parent_window });
                            return Ok(());
                        } else if !self.destroyed.is_empty() || self.popmgr.popup_id(settings.id).is_some() || self.popmgr.active_grab().is_some()
                        {
                            // must clean up popup chains so that there is just one grab chain...
                            let to_destroy = if settings.grab {
                                if let Some((grab_chain, p_i)) = self.popmgr.active_grab().and_then(|g| self.popmgr.chain_for_popup(g.popup.wl_surface())) {

                                    if let Some(pos) = grab_chain.iter().position(|p| p.data.id  == settings.parent) {
                                        // destroy children of parent
                                        grab_chain.get(pos + 1).map(|g| g.data.id)
                                    }
                                    else {
                                        // destroy whole chain...
                                        grab_chain.get(0).map(|g| g.data.id)
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            if let Some(to_destroy) = to_destroy {
                                _ = self.destroy_popup(to_destroy, true);
                            }

                            if self.popmgr.popup_id(settings.id).is_some() {
                                let _  = self.handle_action(Action::Popup(platform_specific::wayland::popup::Action::Destroy { id: settings.id }));
                            }
                            if self.pending_popup.replace((settings, 0)).is_none() {
                                let timer = cctk::sctk::reexports::calloop::timer::Timer::from_duration(Duration::from_millis(30));
                                let queue_handle = self.queue_handle.clone();
                                _ = self.loop_handle.insert_source(timer, move |_, _, state| {
                                    let Some((settings, attempt)) = state.pending_popup.take() else {
                                        return TimeoutAction::Drop;
                                    };
                                    // check if the mismatch still exists...
                                    if !state.destroyed.is_empty() || state.popmgr.popup_id(settings.id).is_some_and(|p|
                                    state.popmgr.popups().any(|parent| parent.popup.wl_surface() == p.data.parent.wl_surface() && parent.data.id == settings.parent))
                                    {
                                        if attempt < 5 {
                                            state.pending_popup = Some((settings, attempt+1));
                                            TimeoutAction::ToDuration(Duration::from_millis(30))
                                        }
                                        else {
                                            TimeoutAction::Drop
                                        }
                                    } else {
                                        let parent_window = settings.parent;
                                        match state.get_popup(settings) {
                                            Ok((id, parent_id, toplevel_id, surface, common)) => {
                                                let wl_surface = surface.wl_surface().clone();
                                                receive_frame(&mut state.frame_status, &wl_surface);
                                                send_event(&state.events_sender, &state.proxy,
                                                    SctkEvent::PopupEvent {
                                                        variant: crate::platform_specific::wayland::sctk_event::PopupEventVariant::Created(queue_handle.clone(), surface, id, common, state.connection.display()),
                                                        toplevel_id, parent_id, id: wl_surface, parent_window });
                                            }
                                            Err(err) => {
                                                log::error!("Failed to create popup. {err:?}");
                                            }
                                        };
                                        TimeoutAction::Drop
                                    }
                                });
                            }
                        } else {
                            let parent_window = settings.parent;
                            match self.get_popup(settings) {
                                Ok((id, parent_id, toplevel_id, surface, common)) => {
                                    let wl_surface = surface.wl_surface().clone();
                                    send_event(&self.events_sender, &self.proxy,
                                        SctkEvent::PopupEvent {
                                            variant: crate::platform_specific::wayland::sctk_event::PopupEventVariant::Created(
                                                self.queue_handle.clone(), surface, id, common, self.connection.display()
                                            ),
                                            toplevel_id, parent_id, id: wl_surface, parent_window }
                                    );
                                }
                                Err(err) => {
                                    log::error!("Failed to create popup. {err:?}");
                                }
                            }
                        }
                    },
                    // XXX popup destruction must be done carefully
                    // first destroy the uppermost popup, then work down to the requested popup
                    platform_specific::wayland::popup::Action::Destroy { id } => {
                        if let Some(value) = self.destroy_popup(id, false) {
                            return value;
                        }
                    },
                    platform_specific::wayland::popup::Action::Size { id, width, height } => {
                        if let Some(sctk_popup) = self
                            .popmgr.popup_id_mut(id)
                        {
                            // update geometry
                            // update positioner
                            sctk_popup.set_size(width, height, TOKEN_CTR.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
                            let surface = sctk_popup.popup.wl_surface().clone();
                            _ = send_event(&self.events_sender, &self.proxy,
                                SctkEvent::PopupEvent { variant: crate::sctk_event::PopupEventVariant::Size(width, height), toplevel_id: sctk_popup.data.parent.wl_surface().clone(), parent_id: sctk_popup.data.parent.wl_surface().clone(), id: surface, parent_window: sctk_popup.data.parent_window });
                        }
                    },
                    platform_specific::wayland::popup::Action::Reposition { id, positioner } => {
                        if let Some(sctk_popup) = self
                            .popmgr.popup_id_mut(id)
                        {
                            sctk_popup.data.positioner.set_anchor(positioner.anchor);
                            sctk_popup.data.positioner.set_anchor_rect(
                                positioner.anchor_rect.x,
                                positioner.anchor_rect.y,
                                positioner.anchor_rect.width,
                                positioner.anchor_rect.height,
                            );
                            if let Ok(constraint_adjustment) =
                                positioner.constraint_adjustment.try_into()
                            {
                               sctk_popup.data.positioner.set_constraint_adjustment(constraint_adjustment);
                            }
                            sctk_popup.data.positioner.set_gravity(positioner.gravity);
                            sctk_popup.data.positioner.set_offset(
                                positioner.offset.0,
                                positioner.offset.1,
                            );
                            if positioner.reactive {
                               sctk_popup.data.positioner.set_reactive();
                            }
                            let guard =sctk_popup.common.lock().unwrap();
                            let w = guard.size.width;
                            let h = guard.size.height;
                            drop(guard);
                            let size = positioner.size.unwrap_or((w, h));
                            sctk_popup.popup
                                        .xdg_surface()
                                        .set_window_geometry(0, 0, w as i32, h as i32);
                            sctk_popup.update_viewport(w, h);
                            // update positioner
                            sctk_popup.data.positioner.set_size(w as i32, h as i32);
                            sctk_popup.popup.reposition(&sctk_popup.data.positioner, TOKEN_CTR.fetch_add(1, std::sync::atomic::Ordering::Relaxed));                        let surface = sctk_popup.popup.wl_surface().clone();
                            _ = send_event(&self.events_sender, &self.proxy,
                                SctkEvent::PopupEvent { variant: crate::sctk_event::PopupEventVariant::Size(size.0, size.1), toplevel_id: sctk_popup.data.parent.wl_surface().clone(), parent_id: sctk_popup.data.parent.wl_surface().clone(), id: surface, parent_window: sctk_popup.data.parent_window });
                        }
                    },
                }
            },
            Action::Activation(activation_event) => match activation_event {
                platform_specific::wayland::activation::Action::RequestToken { app_id, window, channel } => {
                    if let Some(activation_state) = self.activation_state.as_ref() {
                        let (seat_and_serial, surface) = if let Some(id) = window {
                            let surface = self.windows.iter().find(|w| w.id == id)
                                .map(|w| w.wl_surface(&self.connection).clone())
                                .or_else(|| self.layer_surfaces.iter().find(|l| l.id == id)
                                    .map(|l| l.surface.wl_surface().clone())
                                );
                            let seat_and_serial = surface.as_ref().and_then(|surface| {
                                self.seats.first().and_then(|seat| if seat.kbd_focus.as_ref().map(|focus| focus == surface).unwrap_or(false) {
                                    seat.last_kbd_press.as_ref().map(|(_, serial)| (seat.seat.clone(), *serial))
                                } else if seat.ptr_focus.as_ref().map(|focus| focus == surface).unwrap_or(false) {
                                    seat.last_ptr_press.as_ref().map(|(_, _, serial)| (seat.seat.clone(), *serial))
                                } else {
                                    None
                                })
                            });

                            (seat_and_serial, surface)
                        } else {
                            (None, None)
                        };


                        activation_state.request_token_with_data(&self.queue_handle,
                            IcedRequestData::new(RequestData {
                                    app_id,
                                    seat_and_serial,
                                    surface,
                                },
                            self.activation_token_ctr
                            )
                        );
                        _ = self.token_senders.insert(self.activation_token_ctr, channel);
                        self.activation_token_ctr = self.activation_token_ctr.wrapping_add(1);
                    } else {
                        // if we don't have the global, we don't want to stall the app
                        _ = channel.send(None);
                    }
                },
                platform_specific::wayland::activation::Action::Activate { window, token } => {
                    if let Some(activation_state) = self.activation_state.as_ref() {
                        if let Some(surface) = self.windows.iter().find(|w| w.id == window).map(|w| w.wl_surface(&self.connection)) {
                            activation_state.activate::<SctkState>(&surface, token)
                        }
                    }
                },
            },
            Action::SessionLock(action) => match action {
                platform_specific::wayland::session_lock::Action::Lock => {
                    if self.session_lock.is_none() {
                        // TODO send message on error? When protocol doesn't exist.
                        self.session_lock = self.session_lock_state.lock(&self.queue_handle).ok();
                        send_event(&self.events_sender, &self.proxy, SctkEvent::SessionLocked);
                    }
                }
                platform_specific::wayland::session_lock::Action::Unlock => {
                    if let Some(session_lock) = self.session_lock.take() {
                        session_lock.unlock();
                    }
                    // Make sure server processes unlock before client exits
                    let _ = self.connection.roundtrip();

                    send_event(&self.events_sender, &self.proxy, SctkEvent::SessionUnlocked);
                }
                platform_specific::wayland::session_lock::Action::LockSurface { id, output } => {
                    // Should we panic if the id does not match?
                    if self.lock_surfaces.iter().any(|s| s.output == output) {
                        log::warn!("Cannot create multiple lock surfaces for a single output.");
                        return Ok(());
                    }
                    // TODO how to handle this when there's no lock?
                    if let Some((surface, _)) = self.get_lock_surface(id, &output) {
                        let wl_surface = surface.wl_surface();

                        receive_frame(&mut self.frame_status, &wl_surface);
                    }
                }
                platform_specific::wayland::session_lock::Action::DestroyLockSurface { id } => {
                    if let Some(i) =
                        self.lock_surfaces.iter().position(|s| {
                            s.id == id
                        })
                    {
                        let surface = self.lock_surfaces.remove(i);
                        if let Some(blurred) = self.blur_surfaces.remove(&surface.id) {
                            blurred.destroy();
                        }
                        _ = self.corner_radii.remove(&id);

                        let (removed, remaining): (Vec<_>, Vec<_>) =  self
                            .subsurfaces
                            .drain(..)
                            .partition(|s| {
                                s.instance.parent == *surface.session_lock_surface.wl_surface()
                            });

                        self.subsurfaces = remaining;
                        for s in removed
                        {
                            crate::subsurface_widget::remove_iced_subsurface(
                                &s.instance.wl_surface,
                            );
                            send_event(&self.events_sender, &self.proxy,
                                SctkEvent::SubsurfaceEvent( crate::sctk_event::SubsurfaceEventVariant::Destroyed(s.instance) )
                            );
                        }
                        if let Some(id) = self.id_map.remove(&surface.session_lock_surface.wl_surface().id()) {
                            _ = self.destroyed.insert(id);
                        }

                        send_event(&self.events_sender, &self.proxy, SctkEvent::SessionLockSurfaceDone { surface: surface.session_lock_surface.wl_surface().clone() });
                    }
                }
            }
            Action::OverlapNotify(id, enabled) => {
                if let Some(layer_surface) = self.layer_surfaces.iter_mut().find(|l| l.id == id) {
                    let Some(overlap_notify_state) = self.overlap_notify.as_ref() else {
                        log::error!("Overlap notify is not supported.");
                        return Ok(());
                    };
                    let my_id = layer_surface.surface.wl_surface().id();
                    if enabled && !self.overlap_notifications.contains_key(&my_id) {
                        let SurfaceKind::Wlr(wlr) = &layer_surface.surface.kind() else {
                            log::error!("Overlap notify is not supported for non wlr surface.");
                            return Ok(());
                        };
                        let notification = overlap_notify_state.notify.notify_on_overlap(wlr, &self.queue_handle, OverlapNotificationV1 { surface: layer_surface.surface.wl_surface().clone() });
                        _ = self.overlap_notifications.insert(my_id, notification);
                    } else if !enabled {
                        _ = self.overlap_notifications.remove(&my_id);
                    }
                } else {
                    log::error!("Overlap notify subscription cannot be created for surface. No matching layer surface found.");
                }
            },
            Action::Subsurface(action) => match action {
                subsurface::Action::Subsurface { subsurface: subsurface_settings } => {
                    let parent_id = subsurface_settings.parent;
                    if let Ok((_, parent, subsurface, common_surface, common)) = self.get_subsurface(subsurface_settings.clone()) {
                        // TODO Ashley: all surfaces should probably have an optional title for a11y if nothing else
                        receive_frame(&mut self.frame_status, &subsurface);
                        send_event(&self.events_sender, &self.proxy,
                            SctkEvent::SubsurfaceEvent (crate::sctk_event::SubsurfaceEventVariant::Created{
                                parent_id,
                                parent,
                                surface: subsurface,
                                qh: self.queue_handle.clone(),
                                common_surface,
                                surface_id: subsurface_settings.id,
                                common,
                                display: self.connection.display(),
                                z: subsurface_settings.z,
                            })
                        );
                    }
                },
                subsurface::Action::Destroy { id } => {
                    let mut destroyed = vec![];
                    if let Some(subsurface) = self.subsurfaces.iter().position(|s| s.id == id) {
                        let subsurface = self.subsurfaces.remove(subsurface);
                        destroyed.push((subsurface.instance.wl_surface.clone(), subsurface.instance.parent.clone(), subsurface.id));

                        subsurface.instance.wl_surface.attach(None, 0, 0);
                        subsurface.instance.wl_surface.commit();
                        send_event(&self.events_sender, &self.proxy,
                            SctkEvent::SubsurfaceEvent( crate::sctk_event::SubsurfaceEventVariant::Destroyed(subsurface.instance) )
                        );
                    }
                    for (destroyed, parent, id) in destroyed {
                        if let Some(blurred) = self.blur_surfaces.remove(&id) {
                            blurred.destroy();
                        }
                        _ = self.corner_radii.remove(&id);

                        if let Some((wl_surface, f)) = self.seats.iter_mut().find(|f| {
                            f.kbd_focus.as_ref().is_some_and(|f| *f == destroyed)
                        }).and_then(|f| Some((parent, &mut f.kbd_focus))) {
                            *f = Some(wl_surface);
                        }
                    }
                },
                subsurface::Action::Reposition { id, x, y } => {
                    if let Some(subsurface) = self.subsurfaces.iter_mut().find(|s| s.id == id) {
                        subsurface.instance.wl_subsurface.set_position(x, y);
                        subsurface.instance.wl_surface.commit();
                        if let Some(b) = subsurface.instance.bounds.as_mut() {
                            b.x = x as f32;
                            b.y = y as f32;
                        }
                    }
                },
            },
            Action::InhibitShortcuts(v) => {
                if let Some(manager) = self.inhibitor_manager.as_ref() {
                    if let Some(inhibit) = self.inhibitor.take() {
                        inhibit.destroy();
                    }
                    if v {
                        self.inhibitor = self.seats.iter().next()
                        .and_then(|s| s.kbd_focus.as_ref().map(|surface| manager.inhibit_shortcuts(surface, &s.seat, &self.queue_handle, ())));
                    }
                }
            }
            Action::RoundedCorners(id, v) => {
                if let Some(manager) = self.corner_radius_manager.as_ref() {
                    enum Surface {
                        Xdg(XdgSurface, Option<XdgToplevel>),
                        Wlr(ZwlrLayerSurfaceV1),
                    }
                    let s = if let Some(w) = self.windows.iter_mut().find(|w| w.id == id) {
                        Some((Surface::Xdg(w.xdg_surface(&self.connection), Some(w.xdg_toplevel(&self.connection))), w.window.surface_size().cast::<f64>().to_logical(w.window.scale_factor())))
                    } else if let Some(p) = self.popmgr.popup_id_mut(id) {
                        let guard = p.common.lock().unwrap();
                        Some((Surface::Xdg(p.popup.xdg_surface().clone(), None), guard.size.cast::<f64>()))
                    } else if let Some(l) =  self.layer_surfaces.iter_mut().find(|l| l.id == id) {
                        let guard = l.common.lock().unwrap();
                        match l.surface.kind() {
                            SurfaceKind::Wlr(l) => Some((Surface::Wlr(l.clone()), guard.size.cast::<f64>())),
                            _ => None
                        }
                    } else {
                        None
                    };
                    if let Some((s, geo_size)) = s {
                        let half_min_dim = (geo_size.width as u32).min(geo_size.height as u32) / 2;

                        if let Some(radii) = v {
                            let adjusted_radii  = CornerRadius {
                                top_left: radii.top_left.min(half_min_dim),
                                top_right: radii.top_right.min(half_min_dim),
                                bottom_right: radii.bottom_right.min(half_min_dim),
                                bottom_left: radii.bottom_left.min(half_min_dim),
                            };
                            if let Some((protocol_object, corner_radii)) = self.corner_radii.get_mut(&id) {
                                if *corner_radii != Some(adjusted_radii) {
                                    match protocol_object.0.as_ref() {
                                        CornerRadiusWrapper::Xdg(protocol_object) => protocol_object.set_radius(
                                            adjusted_radii.top_left,
                                            adjusted_radii.top_right,
                                            adjusted_radii.bottom_right,
                                            adjusted_radii.bottom_left,
                                        ),
                                        CornerRadiusWrapper::Wlr(protocol_object) => protocol_object.set_radius(
                                            adjusted_radii.top_left,
                                            adjusted_radii.top_right,
                                            adjusted_radii.bottom_right,
                                            adjusted_radii.bottom_left,
                                    )
                                };
                                    *corner_radii = Some(adjusted_radii.clone());
                                }
                            } else {

                                let protocol_object = match s {
                                    Surface::Xdg(s, w) => {
                                        if manager.version() == 1 {
                                            if let Some(w) = w {
                                                CornerRadiusWrapper::Xdg(manager.get_corner_radius(&w, &self.queue_handle, ()))
                                            } else {
                                                log::error!("Corner radius is not supported for popups on xdg shell v1");
                                                return Ok(());
                                            }
                                        } else {
                                            CornerRadiusWrapper::Xdg(manager.get_corner_radius_surface(&s, &self.queue_handle, ()))}
                                        }
                                    Surface::Wlr(l) => {
                                        if manager.version() == 1 {
                                            return Ok(());
                                        }
                                        CornerRadiusWrapper::Wlr(manager.get_corner_radius_layer(&l, &self.queue_handle, ()))}
                                };
                                match &protocol_object {
                                    CornerRadiusWrapper::Xdg(protocol_object) => protocol_object.set_radius(
                                        adjusted_radii.top_left,
                                        adjusted_radii.top_right,
                                        adjusted_radii.bottom_right,
                                        adjusted_radii.bottom_left,
                                    ),
                                    CornerRadiusWrapper::Wlr(protocol_object) => protocol_object.set_radius(
                                        adjusted_radii.top_left,
                                        adjusted_radii.top_right,
                                        adjusted_radii.bottom_right,
                                        adjusted_radii.bottom_left,
                                    )
                                };
                                _ = self.corner_radii.insert(id, (SctkCornerRadius(Arc::new(protocol_object)), Some(adjusted_radii.clone())));
                            }
                        } else {
                            if let Some(old) = self.corner_radii.get_mut(&id) {
                                match old.0.0.as_ref() {
                                    CornerRadiusWrapper::Xdg(protocol_object) => protocol_object.unset_radius(),
                                    CornerRadiusWrapper::Wlr(protocol_object) => {
                                        protocol_object.unset_radius()
                                    }
                                };
                                old.1 = None;
                            }
                        }
                        let common = self.popmgr.popup_id_mut(id).map(|p| p.common.clone()).or_else(|| self.layer_surfaces.iter().find(|l| l.id == id).map(|l| l.common.clone()));
                        if let Some(common) = common {
                            common.lock().unwrap().corner_radius = v.zip(self.corner_radii.get(&id)).map(|(radius, (object, _))| (Arc::downgrade(&object.0), radius, None));
                        }
                    } else {
                        if let Some(v) = v {
                            _ = self.pending_corner_radius.insert(id, v);
                        } else {
                            _ = self.pending_corner_radius.remove(&id);
                        }
                    }
                }
            }
            Action::WarpPointer { surface: id, position } => {
                if !position.x.is_finite() || !position.y.is_finite() {
                    return Ok(());
                }

                let Some(manager) = self.pointer_warp_manager.as_ref() else {
                    return Ok(());
                };

                let surface_and_size = self
                    .windows
                    .iter()
                    .find(|window| window.id == id)
                    .map(|window| {
                        let size = window
                            .window
                            .surface_size()
                            .cast::<f64>()
                            .to_logical(window.window.scale_factor());
                        (
                            window.wl_surface(&self.connection),
                            size.width,
                            size.height,
                        )
                    })
                    .or_else(|| {
                        self.layer_surfaces
                            .iter()
                            .find(|layer| layer.id == id)
                            .map(|layer| {
                                let common = layer.common.lock().unwrap();
                                (
                                    layer.surface.wl_surface().clone(),
                                    f64::from(common.size.width),
                                    f64::from(common.size.height),
                                )
                            })
                    })
                    .or_else(|| {
                        self.popmgr.popup_id(id).map(|popup| {
                            let common = popup.common.lock().unwrap();
                            (
                                popup.popup.wl_surface().clone(),
                                f64::from(common.size.width),
                                f64::from(common.size.height),
                            )
                        })
                    })
                    .or_else(|| {
                        self.lock_surfaces
                            .iter()
                            .find(|surface| surface.id == id)
                            .map(|surface| {
                                let common = surface.common.lock().unwrap();
                                (
                                    surface.session_lock_surface.wl_surface().clone(),
                                    f64::from(common.size.width),
                                    f64::from(common.size.height),
                                )
                            })
                    })
                    .or_else(|| {
                        self.subsurfaces
                            .iter()
                            .find(|subsurface| subsurface.id == id)
                            .map(|subsurface| {
                                let common = subsurface.common.lock().unwrap();
                                (
                                    subsurface.instance.wl_surface.clone(),
                                    f64::from(common.size.width),
                                    f64::from(common.size.height),
                                )
                            })
                    });
                let Some((surface, width, height)) = surface_and_size else {
                    return Ok(());
                };

                let (x, y) = (f64::from(position.x), f64::from(position.y));
                if !width.is_finite()
                    || !height.is_finite()
                    || x < 0.0
                    || y < 0.0
                    || x > width
                    || y > height
                {
                    return Ok(());
                }

                let Some((pointer, serial)) = self.seats.first().and_then(|seat| {
                    Some((seat.ptr.as_ref()?.pointer(), seat.last_ptr_enter?))
                }) else {
                    return Ok(());
                };

                manager.warp_pointer(
                    &surface,
                    pointer,
                    x,
                    y,
                    serial,
                );
            }
            Action::BlurSurface(id, rectangles) => {
                use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_manager_v1;

                if let Some(bg_effect_mgr) = self.ext_background_effect_manager.as_mut() && !bg_effect_mgr.capabilities().contains(ext_background_effect_manager_v1::Capability::Blur) {
                    bg_effect_mgr.enqueue(id, rectangles.clone());
                    return Ok(());
                }

                let s = if let Some(s) = self.popmgr.popup_id(id) {
                    s.popup.wl_surface()
                } else if let Some(s) = self.layer_surfaces.iter().find(|s| s.id == id) {
                    s.surface.wl_surface()
                } else if let Some(s) = self.lock_surfaces.iter().find(|s| s.id == id) {
                    s.session_lock_surface.wl_surface()
                } else if let Some(subsurface) = self.subsurfaces.iter().find(|s| s.id == id) {
                    &subsurface.instance.wl_surface
                } else {
                    log::info!("Failed to find surface for blur action");
                    if let Some(rectangles) = rectangles {
                        _ = self.pending_blur.insert(id, rectangles.clone());
                    }
                    return Ok(());
                }.clone();
                self.apply_blur(id, rectangles, &s)
            },
        };
        Ok(())
    }

    fn destroy_popup(
        &mut self,
        id: core::window::Id,
        ignore_children: bool,
    ) -> Option<Result<(), Infallible>> {
        let Some(to_destroy) = self.popmgr.popup_id(id) else {
            if self.pending_popup.take().is_none_or(|p_id| p_id.0.id != id) {
                log::warn!(
                    "Destroyed popup does not exist. {id:?}, existing: {:?}",
                    self.popmgr.popups().map(|p| p.data.id).collect::<Vec<_>>()
                );
            }
            return Some(Ok(()));
        };
        let s = to_destroy.popup.wl_surface().clone();
        let d: Option<Vec<_>> = if ignore_children {
            self.popmgr.remove(&s).map(|v| v.collect())
        } else {
            self.popmgr.remove_ignore_children(&s).map(|v| v.collect())
        };
        let Some(to_destroy) = d else {
            return Some(Ok(()));
        };

        for popup in to_destroy {
            if let Some(id) = self.id_map.remove(&popup.popup.wl_surface().id())
            {
                _ = self.destroyed.insert(id);
            }

            if let Some(blurred) = self.blur_surfaces.remove(&id) {
                blurred.destroy();
            }
            _ = self.corner_radii.remove(&id);

            let (removed, remaining): (Vec<_>, Vec<_>) = self
                .subsurfaces
                .drain(..)
                .partition(|s| s.instance.parent == *popup.popup.wl_surface());

            self.subsurfaces = remaining;
            for s in removed {
                crate::subsurface_widget::remove_iced_subsurface(
                    &s.instance.wl_surface,
                );
                send_event(
                    &self.events_sender,
                    &self.proxy,
                    SctkEvent::SubsurfaceEvent(
                        crate::sctk_event::SubsurfaceEventVariant::Destroyed(
                            s.instance,
                        ),
                    ),
                );
            }
            _ = send_event(
                &self.events_sender,
                &self.proxy,
                SctkEvent::PopupEvent {
                    variant: crate::sctk_event::PopupEventVariant::Done,
                    parent_window: popup.data.parent_window,
                    toplevel_id: popup.data.toplevel.clone(),
                    parent_id: popup.data.parent.wl_surface().clone(),
                    id: popup.popup.wl_surface().clone(),
                },
            );
        }
        None
    }

    fn apply_blur(
        &mut self,
        id: core::window::Id,
        rectangles: Option<Vec<Rectangle>>,
        s: &WlSurface,
    ) {
        let existing_blur = self.blur_surfaces.entry(id);

        match (existing_blur, rectangles) {
            (Entry::Occupied(occupied_entry), None) => {
                let blur_surface = occupied_entry.remove();
                blur_surface.destroy();
            }
            (Entry::Occupied(mut occupied_entry), Some(rectangles)) => {
                let blur_surface = occupied_entry.get_mut();
                let region = self
                    .compositor_state
                    .wl_compositor()
                    .create_region(&self.queue_handle, ());
                for rect in rectangles.into_iter() {
                    region.add(
                        rect.x.round() as i32,
                        rect.y.round() as i32,
                        rect.width.round() as i32,
                        rect.height.round() as i32,
                    );
                }

                // update existing blur surfaces
                blur_surface.set_blur_region(Some(&region));
            }
            (Entry::Vacant(..), None) => {
                // nothing to remove
            }
            (Entry::Vacant(vacant_entry), Some(rectangles)) => {
                if self.ext_background_effect_manager.is_none() {
                    log::error!("Blur effect is not supported.");
                    return;
                }
                let region = self
                    .compositor_state
                    .wl_compositor()
                    .create_region(&self.queue_handle, ());
                for rect in rectangles {
                    region.add(
                        rect.x.round() as i32,
                        rect.y.round() as i32,
                        rect.width.round() as i32,
                        rect.height.round() as i32,
                    );
                }

                let blur_manager =
                    self.ext_background_effect_manager.as_mut().unwrap();
                let blur_surface = blur_manager.blur(s, &self.queue_handle);
                blur_surface.set_blur_region(Some(&region));
                _ = vacant_entry.insert(blur_surface);
            }
        }
    }

    pub fn get_subsurface(
        &mut self,
        settings: SctkSubsurfaceSettings,
    ) -> Result<
        (
            core::window::Id,
            WlSurface,
            WlSurface,
            CommonSurface,
            Arc<Mutex<Common>>,
        ),
        SubsurfaceCreationError,
    > {
        let Some(subsurface_state) = self.subsurface_state.clone() else {
            return Err(SubsurfaceCreationError::Unsupported);
        };
        if self.layer_surfaces.iter().any(|s| s.id == settings.id)
            || self.windows.iter().any(|w| w.id == settings.id)
            || self.popmgr.popup_id(settings.id).is_some()
            || self.subsurfaces.iter().any(|s| s.id == settings.id)
        {
            log::warn!("Subsurface with id {:?} already exists", settings.id);
            return Err(SubsurfaceCreationError::AlreadyExists);
        }

        let size = settings.size.unwrap_or(Size::new(1., 1.));
        let half_w = size.width / 2.;
        let half_h = size.height / 2.;

        let mut loc = settings.loc;
        match settings.gravity {
            wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::None => {
                // center on
                loc.x -= half_w;
                loc.y -= half_h;
            },
            wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::Top => {
                loc.x -= half_w;
                loc.y -= size.height;
            },
            wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::Bottom => {
                loc.x -= half_w;
            },
            wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::Left => {
                loc.y -= half_h;
                loc.x -= size.width;
            },
            wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::Right => {
                loc.y -= half_h;
            },
            wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::TopLeft => {
                loc.y -= size.height;
                loc.x -= size.width;
            },
            wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::BottomLeft => {
                loc.x -= size.width;
            },
            wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::TopRight => {
                loc.y -= size.height;
            },
            wayland_protocols::xdg::shell::client::xdg_positioner::Gravity::BottomRight => {},
            _ => unimplemented!(),
        };
        let bounds = Rectangle::new(loc, size);

        let parent = if let Some(parent) =
            self.layer_surfaces.iter().find(|l| l.id == settings.parent)
        {
            PopupParent::LayerSurface(parent.surface.wl_surface().clone())
        } else if let Some(parent) =
            self.windows.iter().find(|w| w.id == settings.parent)
        {
            PopupParent::Window(parent.wl_surface(&self.connection))
        } else if let Some(parent) = self.popmgr.popup_id(settings.parent) {
            PopupParent::Popup(parent.popup.wl_surface().clone())
        } else if let Some(i) = self
            .lock_surfaces
            .iter()
            .position(|p| p.id == settings.parent)
        {
            let parent = &self.lock_surfaces[i];
            PopupParent::Popup(parent.session_lock_surface.wl_surface().clone())
        } else {
            return Err(SubsurfaceCreationError::ParentMissing);
        };

        let wl_surface =
            self.compositor_state.create_surface(&self.queue_handle);
        _ = self.id_map.insert(wl_surface.id(), settings.id.clone());

        for s in self.seats.iter_mut() {
            if s.kbd_focus
                .as_ref()
                .is_some_and(|f| f == parent.wl_surface())
            {
                s.kbd_focus = Some(wl_surface.clone());
            }
        }
        let parent_wl_surface = parent.wl_surface();
        let wl_subsurface = subsurface_state.wl_subcompositor.get_subsurface(
            &wl_surface,
            parent_wl_surface,
            &self.queue_handle,
            (),
        );
        wl_subsurface.set_position(bounds.x as i32, bounds.y as i32);
        _ = wl_surface.frame(&self.queue_handle, wl_surface.clone());
        if let Some(zone) = &settings.input_zone {
            let region = self
                .compositor_state
                .wl_compositor()
                .create_region(&self.queue_handle, ());
            for rect in zone {
                region.add(
                    rect.x.round() as i32,
                    rect.y.round() as i32,
                    rect.width.round() as i32,
                    rect.height.round() as i32,
                );
            }
            wl_surface.set_input_region(Some(&region));
            region.destroy();
        }

        if let Some(old) = self.blur_surfaces.remove(&settings.id) {
            old.destroy();
        }
        _ = self.corner_radii.remove(&settings.id);

        if let Some(blur) = self.pending_blur.remove(&settings.id) {
            _ = self.apply_blur(settings.id, Some(blur), &wl_surface);
        }

        let wp_viewport = subsurface_state.wp_viewporter.get_viewport(
            &wl_surface,
            &self.queue_handle,
            cctk::sctk::globals::GlobalData,
        );
        let wp_fractional_scale = self
            .fractional_scaling_manager
            .as_ref()
            .map(|fsm| fsm.fractional_scaling(&wl_surface, &self.queue_handle));

        let wp_alpha_modifier_surface = subsurface_state
            .wp_alpha_modifier
            .as_ref()
            .map(|wp_alpha_modifier| {
                wp_alpha_modifier.get_surface(
                    &wl_surface,
                    &self.queue_handle,
                    (),
                )
            });
        wp_viewport.set_destination(size.width as i32, size.height as i32);

        let mut common: Common =
            LogicalSize::new(size.width as u32, size.height as u32).into();
        let instance = SubsurfaceInstance {
            wl_surface: wl_surface.clone(),
            wl_subsurface: wl_subsurface.clone(),
            wp_viewport: wp_viewport.clone(),
            wp_alpha_modifier_surface: wp_alpha_modifier_surface,
            wp_fractional_scale,

            wl_buffer: None,
            bounds: Some(bounds),
            transform:
                cctk::wayland_client::protocol::wl_output::Transform::Normal,
            z: settings.z,
            parent: parent_wl_surface.clone(),
        };
        common.wp_viewport = Some(wp_viewport);
        let common = Arc::new(Mutex::new(common));

        for focus in &mut self.seats {
            if focus
                .kbd_focus
                .as_ref()
                .is_some_and(|s| s == parent_wl_surface)
            {
                let id = winit::window::WindowId::from_raw(
                    wl_surface.id().as_ptr() as usize,
                );
                self.sctk_events.push(SctkEvent::Winit(
                    id,
                    winit::event::WindowEvent::Focused(true),
                ));
                self.sctk_events.push(SctkEvent::KeyboardEvent {
                    variant: KeyboardEventVariant::Enter(wl_surface.clone()),
                    kbd_id: focus.kbd.clone().unwrap(),
                    seat_id: focus.seat.clone(),
                    surface: wl_surface.clone(),
                });
                focus.kbd_focus = Some(wl_surface.clone());
            }
        }
        let id = settings.id;
        self.subsurfaces.push(SctkSubsurface {
            common: common.clone(),
            steals_keyboard_focus: settings.steal_keyboard_focus,
            id: settings.id,
            instance,
            settings,
        });
        // XXX subsurfaces need to be sorted by z in descending order
        self.subsurfaces
            .sort_by(|a, b| b.instance.z.cmp(&a.instance.z));
        if let Some(corners) = self.pending_corner_radius.remove(&id) {
            self.handle_action(Action::RoundedCorners(id, Some(corners)));
        }

        wl_surface.commit();
        Ok((
            id,
            parent.wl_surface().clone(),
            wl_surface.clone(),
            CommonSurface::Subsurface {
                parent: parent.wl_surface().clone(),
                wl_surface,
                wl_subsurface,
            },
            common,
        ))
    }
}

pub(crate) fn send_event(
    sender: &mpsc::UnboundedSender<Control>,
    proxy: &winit::event_loop::EventLoopProxy,
    sctk_event: SctkEvent,
) {
    _ = sender
        .unbounded_send(Control::PlatformSpecific(Event::Wayland(sctk_event)));
    proxy.wake_up();
}

delegate_noop!(SctkState: ignore WlSubsurface);
delegate_noop!(SctkState: ignore WlRegion);
delegate_noop!(SctkState: WpPointerWarpV1);
delegate_noop!(SctkState: CosmicSessionLockLayerManagerV1);
