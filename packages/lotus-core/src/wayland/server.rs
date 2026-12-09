//! Embedded Wayland server state and protocol handlers using Smithay.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use crossbeam_channel::Sender;
use log::{debug, info, warn};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::Buffer;
use smithay::delegate_compositor;
use smithay::delegate_cursor_shape;
use smithay::delegate_data_device;
use smithay::delegate_dmabuf;
use smithay::delegate_output;
use smithay::delegate_pointer_constraints;
use smithay::delegate_presentation;
use smithay::delegate_relative_pointer;
use smithay::delegate_seat;
use smithay::delegate_shm;
use smithay::delegate_viewporter;
use smithay::delegate_xdg_shell;
use smithay::delegate_xdg_decoration;
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1;
use smithay::delegate_xwayland_shell;
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::utils::{IsAlive, Logical, Point, Serial, Transform};
use smithay::wayland::buffer::BufferHandler;
use smithay::backend::renderer::utils::{
    on_commit_buffer_handler, with_renderer_surface_state, Buffer as RendererBuffer,
};
use smithay::wayland::compositor::{
    get_parent, with_states, CompositorClientState, CompositorHandler, CompositorState,
    SubsurfaceCachedState, SurfaceAttributes, SUBSURFACE_ROLE,
};
use smithay::wayland::selection::data_device::{
    set_data_device_focus, set_data_device_selection, ClientDndGrabHandler, DataDeviceHandler,
    DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::selection::{SelectionHandler, SelectionTarget};
use smithay::wayland::dmabuf::{
    DmabufFeedback, DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface, XdgShellHandler,
    XdgShellState,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{X11Surface, X11Wm, XwmHandler, XwmId};
use smithay::input::pointer::{CursorImageStatus, CursorImageSurfaceData, PointerHandle};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::pointer_constraints::{
    with_pointer_constraint, PointerConstraintsHandler, PointerConstraintsState,
};
use smithay::wayland::presentation::{
    PresentationFeedbackCachedState, PresentationState, Refresh,
};
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::seat::CURSOR_IMAGE_ROLE;
use smithay::wayland::tablet_manager::TabletSeatHandler;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server;
use wayland_server::protocol::wl_buffer::WlBuffer;
use wayland_server::protocol::wl_callback::WlCallback;
use wayland_server::protocol::wl_output::WlOutput;
use wayland_server::protocol::wl_seat::WlSeat;
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::{Client, DisplayHandle, Resource};

use crate::wayland::dmabuf::DmabufFrameDescriptor;
use crate::wayland::vsync_latch::VsyncBufferHolds;

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    pub pane_id: Option<String>,
}
impl wayland_server::backend::ClientData for ClientState {}

struct LotusSurfaceId(u32);
static NEXT_SURFACE_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// Globally unique surface ID across all nested Wayland clients (`wl_surface.id().protocol_id()`
/// is only per-client and collides when Vesktop/Discord/Ghostty open surfaces with the same
/// protocol ID as the primary game surface).
pub fn unique_surface_id(surface: &WlSurface) -> u32 {
    with_states(surface, |states| {
        if let Some(id) = states.data_map.get::<LotusSurfaceId>() {
            return id.0;
        }
        let id = NEXT_SURFACE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        states.data_map.insert_if_missing(|| LotusSurfaceId(id));
        states
            .data_map
            .get::<LotusSurfaceId>()
            .map(|x| x.0)
            .unwrap_or(id)
    })
}

/// Nested client cursor request, forwarded to the host winit window.
#[derive(Debug, Clone)]
pub enum NestedCursor {
    Hidden,
    /// CSS / wp_cursor_shape name (e.g. `"pointer"`, `"text"`).
    Named(String),
    /// RGBA8 (non-premultiplied) bitmap from a cursor `wl_surface` / Xcursor theme.
    Custom {
        rgba: Vec<u8>,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
    },
}

#[derive(Debug)]
pub enum WaylandEvent {
    FrameCommitted(DmabufFrameDescriptor),
    ShmFrameCommitted {
        surface_id: u32,
        commit_seq: u64,
        width: u32,
        height: u32,
        stride: u32,
        data: Vec<u8>,
    },
    SurfaceConfigured { width: u32, height: u32 },
    SurfaceGeometry {
        surface_id: u32,
        geometry: Option<(i32, i32, u32, u32)>,
    },
    XwaylandReady { display_number: u32 },
    ClientConnected,
    ClientDisconnected,
    WindowCreated {
        pane_id: String,
        surface_id: u32,
        title: String,
        app_id: String,
        role: String,
        width: u32,
        height: u32,
    },
    WindowUpdated {
        pane_id: String,
        surface_id: u32,
        title: String,
        app_id: String,
        width: u32,
        height: u32,
    },
    WindowClosed {
        pane_id: String,
        surface_id: u32,
    },
    PopupConfigured {
        pane_id: String,
        surface_id: u32,
        /// Render top-left of the popup's wl_surface buffer in parent-pane logical coordinates.
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    PopupUnmapped {
        pane_id: String,
        surface_id: u32,
    },
    PopupDestroyed {
        pane_id: String,
        surface_id: u32,
    },
    CursorChanged(NestedCursor),
}

#[derive(Clone, Debug)]
pub struct PopupRecord {
    pub surface: PopupSurface,
    pub pane_id: String,
    pub parent_id: u32,
    /// Position of popup's window geometry relative to parent's window geometry.
    pub rel_x: i32,
    pub rel_y: i32,
    /// Position of popup's window geometry relative to the owning pane's toplevel (0,0).
    pub abs_x: i32,
    pub abs_y: i32,
    /// Configured geometry size (logical).
    pub width: i32,
    pub height: i32,
    /// xdg_surface.set_window_geometry offset (loc.x, loc.y) of the popup surface.
    pub geo_offset_x: i32,
    pub geo_offset_y: i32,
    /// Last committed buffer dimensions (0 until first buffer commit).
    pub buf_w: u32,
    pub buf_h: u32,
    pub grabbed: bool,
    pub mapped: bool,
    pub dismissed: bool,
}

impl PopupRecord {
    pub fn render_origin(&self) -> (i32, i32) {
        (self.abs_x - self.geo_offset_x, self.abs_y - self.geo_offset_y)
    }

    pub fn hit_size(&self) -> (i32, i32) {
        let w = if self.buf_w > 0 {
            self.buf_w as i32
        } else {
            self.width.max(1)
        };
        let h = if self.buf_h > 0 {
            self.buf_h as i32
        } else {
            self.height.max(1)
        };
        (w, h)
    }
}

#[derive(Clone, Debug)]
pub struct SubsurfaceRecord {
    pub surface: WlSurface,
    pub pane_id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub mapped: bool,
}

fn point_in_surface_rect(x: f64, y: f64, rx: i32, ry: i32, rw: i32, rh: i32) -> bool {
    rw > 0
        && rh > 0
        && x >= rx as f64
        && x < (rx + rw) as f64
        && y >= ry as f64
        && y < (ry + rh) as f64
}

pub struct VirtualSeatState {
    pub seat: Seat<LotusWaylandState>,
    pub focused_surface: Option<WlSurface>,
    pub last_pointer_focus: Option<WlSurface>,
}

pub struct LotusWaylandState {
    pub display_handle: DisplayHandle,
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: XdgDecorationState,
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: DmabufGlobal,
    pub shm_state: ShmState,
    pub seat_state: SeatState<Self>,
    pub seat: Seat<Self>,
    pub virtual_seats: HashMap<String, VirtualSeatState>,
    pub virtual_seat_pane_ids: Arc<parking_lot::Mutex<HashSet<String>>>,
    pub keep_alive_panes: HashSet<String>,
    pub hidden_panes: HashSet<String>,
    pub active_touch_slots: HashMap<u32, String>,
    pub dirty_virtual_touch_panes: HashSet<String>,
    /// wl_data_device_manager — GTK4 will not open a display without it.
    #[allow(dead_code)]
    pub data_device_state: DataDeviceState,
    #[allow(dead_code)] // retained so the wp_cursor_shape global stays alive
    pub cursor_shape_manager_state: CursorShapeManagerState,
    pub output_manager_state: OutputManagerState,
    pub output: Output,
    pub viewporter_state: ViewporterState,
    /// wp_relative_pointer_manager_v1 — FPS relative aim for nested clients.
    #[allow(dead_code)]
    pub relative_pointer_manager_state: RelativePointerManagerState,
    /// zwp_pointer_constraints_v1 — lock/confine requests from games.
    #[allow(dead_code)]
    pub pointer_constraints_state: PointerConstraintsState,
    /// wp_presentation — DXVK/VKD3D presentation_feedback pacing.
    #[allow(dead_code)]
    pub presentation_state: PresentationState,
    /// Staged/latched wp_presentation_feedback (shared with host pump_frames).
    pub presentation_handoff: crate::wayland::presentation_handoff::SharedPresentationHandoff,
    /// Presentation sequence counter for wp_presentation_feedback.presented.
    pub presentation_seq: u64,
    /// Last cursor surface used by `wl_pointer.set_cursor` (for commit updates).
    pub current_cursor_surface: Option<WlSurface>,
    /// Last surface we gave pointer focus — used to tag cursor events without
    /// re-entering `PointerHandle` (which deadlocks inside `cursor_image`).
    pub last_pointer_focus: Option<WlSurface>,
    pub toplevel: Option<ToplevelSurface>,
    pub toplevels: Vec<ToplevelSurface>,
    pub toplevel_surfaces: HashMap<u32, ToplevelSurface>,
    /// Last `(width, height)` sent in `xdg_toplevel.configure` per toplevel `surface_id`.
    pub last_toplevel_configure: HashMap<u32, (u32, u32)>,
    /// Last `xdg_surface.set_window_geometry` rect emitted per `surface_id`.
    pub last_surface_geometry: HashMap<u32, Option<(i32, i32, u32, u32)>>,
    pub popup_records: HashMap<u32, PopupRecord>,
    pub popup_order: Vec<u32>,
    pub subsurface_records: HashMap<u32, SubsurfaceRecord>,
    pub subsurface_order: Vec<u32>,
    pub swallowed_dismiss_button: Option<u32>,
    pub x11_surfaces: HashMap<u32, X11Surface>,
    pub pane_toplevel_stacks: HashMap<String, Vec<u32>>,
    pub focused_surface: Option<WlSurface>,
    pub pending_frame_callbacks: Arc<Mutex<HashMap<Option<String>, Vec<WlCallback>>>>,
    pub active_dmabuf: Option<Dmabuf>,
    pub previous_dmabuf: Option<Dmabuf>,
    /// Locked vsync: wl_buffers kept alive until a strictly newer frame is presented.
    buffer_holds: HashMap<u32, VsyncBufferHolds<RendererBuffer>>,
    pub event_sender: Sender<WaylandEvent>,
    /// Acquire fences exported this turn, registered on calloop before the next dispatch.
    pending_acquire: Vec<(std::os::fd::OwnedFd, crate::wayland::dmabuf::DmabufFrameDescriptor)>,
    /// This commit's presentation feedback must stay staged until the fence fires.
    acquire_wait: bool,
    pub target_size: (u32, u32),
    pub xwayland_shell_state: XWaylandShellState,
    pub xwm: Option<X11Wm>,
    pub window_id: String,
    pub pane_registrations: Arc<parking_lot::Mutex<Vec<crate::wayland::PaneRegistration>>>,
    pub surface_to_pane: Arc<parking_lot::Mutex<HashMap<u32, String>>>,
    pub splash_or_override_surfaces: Arc<parking_lot::Mutex<std::collections::HashSet<u32>>>,
    pub known_surfaces: HashMap<u32, WlSurface>,
    /// Host monitor refresh in millihertz (e.g. 60000 = 60 Hz). Advertised on wl_output.
    pub refresh_rate_millihertz: u32,
    /// True while atrium is in game-mode (inputs → primary). Overlay clients must
    /// not receive xdg Activated — Discord suppresses desktop Notify while focused.
    pub host_game_mode: bool,
    /// Last NestedPointerLock state we told the host about (debounce).
    pub last_emitted_pointer_lock: bool,
    /// Last pointer location delivered to the primary/game surface (nest logical).
    /// Used to re-enter after F12 instead of warping to output center.
    pub last_primary_pointer_pos: Option<Point<f64, Logical>>,
    /// Compositor-owned PNG bytes offered on `wl_data_device` clipboard (`image/png`).
    pub clipboard_png: Option<Arc<Vec<u8>>>,
}

/// CLOCK_MONOTONIC timestamp for wp_presentation (clk_id = 1).
fn monotonic_now() -> std::time::Duration {
    #[cfg(target_os = "linux")]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime with stack timespec; CLOCK_MONOTONIC is valid.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        if rc == 0 {
            return std::time::Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32);
        }
    }
    std::time::Duration::from_millis(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
    )
}

fn get_toplevel_title_and_app_id(surface: &ToplevelSurface) -> (String, String) {
    with_states(surface.wl_surface(), |states| {
        states.data_map.get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>().and_then(|data| {
            let lock = data.lock().unwrap();
            Some((lock.title.clone().unwrap_or_default(), lock.app_id.clone().unwrap_or_default()))
        })
    }).unwrap_or_default()
}

impl LotusWaylandState {
    pub fn new(
        window_id: String,
        display_handle: DisplayHandle,
        event_sender: Sender<WaylandEvent>,
        presentation_handoff: crate::wayland::presentation_handoff::SharedPresentationHandoff,
        target_size: (u32, u32),
        refresh_rate_millihertz: u32,
        pane_registrations: Arc<parking_lot::Mutex<Vec<crate::wayland::PaneRegistration>>>,
        surface_to_pane: Arc<parking_lot::Mutex<HashMap<u32, String>>>,
        splash_or_override_surfaces: Arc<parking_lot::Mutex<std::collections::HashSet<u32>>>,
    ) -> Self {
        let refresh_rate_millihertz = refresh_rate_millihertz.max(1);
        let compositor_state = CompositorState::new::<Self>(&display_handle);
        let xdg_shell_state = XdgShellState::new::<Self>(&display_handle);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&display_handle);
        let mut dmabuf_state = DmabufState::new();

        // Advertise supported DMA-BUF formats with GPU render node default feedback
        let main_device = std::fs::metadata("/dev/dri/renderD128")
            .or_else(|_| std::fs::metadata("/dev/dri/card1"))
            .map(|m| {
                use std::os::unix::fs::MetadataExt;
                m.rdev()
            })
            .unwrap_or(0);

        // Advertise Linear + Invalid (all modifiers) for the common 8-bit formats.
        // Xwayland/GBM often picks a tiled modifier; Linear-only feedback leaves it
        // unable to present → nested X11 clients hang until XIO timeout.
        let formats = {
            let codes = [
                drm_fourcc::DrmFourcc::Argb8888,
                drm_fourcc::DrmFourcc::Xrgb8888,
                drm_fourcc::DrmFourcc::Abgr8888,
                drm_fourcc::DrmFourcc::Xbgr8888,
                drm_fourcc::DrmFourcc::Abgr2101010,
                drm_fourcc::DrmFourcc::Argb2101010,
            ];
            let modifiers = [
                drm_fourcc::DrmModifier::Linear,
                drm_fourcc::DrmModifier::Invalid,
            ];
            let mut out = Vec::with_capacity(codes.len() * modifiers.len());
            for code in codes {
                for modifier in modifiers {
                    out.push(drm_fourcc::DrmFormat { code, modifier });
                }
            }
            out
        };

        let default_feedback = DmabufFeedbackBuilder::new(main_device, formats)
            .build()
            .unwrap();

        let dmabuf_global = dmabuf_state.create_global_with_default_feedback::<Self>(
            &display_handle,
            &default_feedback,
        );

        let shm_state = ShmState::new::<Self>(&display_handle, vec![]);
        let data_device_state = DataDeviceState::new::<Self>(&display_handle);
        let mut seat_state = SeatState::new();
        let virtual_seat_pane_ids: Arc<parking_lot::Mutex<HashSet<String>>> =
            Arc::new(parking_lot::Mutex::new(HashSet::new()));
        let mut seat = seat_state.new_wl_seat(&display_handle, "lotus-nest-seat");

        let _ = seat.add_keyboard(Default::default(), 200, 25);
        let _ = seat.add_pointer();
        let _ = seat.add_touch();

        // wp_cursor_shape_manager_v1 — Chromium/Discord prefer named shapes over bitmaps.
        let cursor_shape_manager_state = CursorShapeManagerState::new::<Self>(&display_handle);

        let xwayland_shell_state = XWaylandShellState::new::<Self>(&display_handle);

        // 1. Advertise wl_output with zxdg_output_manager_v1
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&display_handle);
        let output = Output::new(
            "lotus-nest-0".into(),
            PhysicalProperties {
                size: (target_size.0 as i32, target_size.1 as i32).into(),
                subpixel: Subpixel::HorizontalRgb,
                make: "Lotus".into(),
                model: "Atrium Virtual Screen".into(),
            },
        );
        let _ = output.create_global::<Self>(&display_handle);
        let mode = Mode {
            size: (target_size.0 as i32, target_size.1 as i32).into(),
            refresh: refresh_rate_millihertz as i32,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        output.set_preferred(mode);

        // 2. Advertise wp_viewporter for pixel-perfect source/dest scaling
        let viewporter_state = ViewporterState::new::<Self>(&display_handle);

        // Relative pointer + constraints so nested games (Overwatch etc.) can lock
        // the pointer and receive raw deltas for mouse-look.
        let relative_pointer_manager_state =
            RelativePointerManagerState::new::<Self>(&display_handle);
        let pointer_constraints_state = PointerConstraintsState::new::<Self>(&display_handle);
        // CLOCK_MONOTONIC = 1 — matches what DXVK/VKD3D expect for presentation_feedback.
        let presentation_state = PresentationState::new::<Self>(&display_handle, 1);

        let refresh_hz = refresh_rate_millihertz as f32 / 1000.0;
        info!(
            "[lotus-nest] initialized nested sub-compositor: wl_output ({}x{}@{:.0}Hz) + wp_viewporter + relative_pointer + pointer_constraints + wp_presentation",
            target_size.0, target_size.1, refresh_hz
        );

        Self {
            display_handle,
            compositor_state,
            xdg_shell_state,
            xdg_decoration_state,
            dmabuf_state,
            dmabuf_global,
            shm_state,
            seat_state,
            seat,
            virtual_seats: HashMap::new(),
            virtual_seat_pane_ids,
            keep_alive_panes: HashSet::new(),
            hidden_panes: HashSet::new(),
            active_touch_slots: HashMap::new(),
            dirty_virtual_touch_panes: HashSet::new(),
            data_device_state,
            cursor_shape_manager_state,
            output_manager_state,
            output,
            viewporter_state,
            relative_pointer_manager_state,
            pointer_constraints_state,
            presentation_state,
            presentation_handoff,
            presentation_seq: 0,
            current_cursor_surface: None,
            last_pointer_focus: None,
            toplevel: None,
            toplevels: Vec::new(),
            toplevel_surfaces: HashMap::new(),
            last_toplevel_configure: HashMap::new(),
            last_surface_geometry: HashMap::new(),
            popup_records: HashMap::new(),
            popup_order: Vec::new(),
            subsurface_records: HashMap::new(),
            subsurface_order: Vec::new(),
            swallowed_dismiss_button: None,
            x11_surfaces: HashMap::new(),
            pane_toplevel_stacks: HashMap::new(),
            focused_surface: None,
            pending_frame_callbacks: Arc::new(Mutex::new(HashMap::new())),
            active_dmabuf: None,
            previous_dmabuf: None,
            buffer_holds: HashMap::new(),
            event_sender,
            pending_acquire: Vec::new(),
            acquire_wait: false,
            target_size,
            xwayland_shell_state,
            xwm: None,
            window_id,
            pane_registrations,
            surface_to_pane,
            splash_or_override_surfaces,
            known_surfaces: HashMap::new(),
            refresh_rate_millihertz,
            // Atrium windows start in game mode.
            host_game_mode: false,
            last_emitted_pointer_lock: false,
            last_primary_pointer_pos: None,
            clipboard_png: None,
        }
    }

    /// Publish PNG bytes onto the nested Wayland clipboard (`image/png`).
    pub fn set_clipboard_image(&mut self, png_bytes: Vec<u8>) {
        self.clipboard_png = Some(Arc::new(png_bytes));
        set_data_device_selection(
            &self.display_handle,
            &self.seat,
            vec!["image/png".to_string()],
            (),
        );
    }

    pub fn take_pending_acquire(
        &mut self,
    ) -> Vec<(std::os::fd::OwnedFd, crate::wayland::dmabuf::DmabufFrameDescriptor)> {
        std::mem::take(&mut self.pending_acquire)
    }

    /// `true` when the frame stays off the host queue until its write fence
    /// signals. `false` when `desc` was already sent and the host may wake now.
    fn arm_acquire_fence(&mut self, desc: crate::wayland::dmabuf::DmabufFrameDescriptor) -> bool {
        let Some(fd) = crate::wayland::dmabuf::export_acquire_fence(&desc.dmabuf) else {
            let _ = self.event_sender.send(WaylandEvent::FrameCommitted(desc));
            return false;
        };
        self.pending_acquire.push((fd, desc));
        true
    }

    pub(crate) fn wake_for_committed_frame(&mut self, surface_id: u32) {
        use std::sync::atomic::Ordering;
        crate::app::NESTED_REDRAW_GEN.fetch_add(1, Ordering::SeqCst);
        let is_primary = {
            let s2p = self.surface_to_pane.lock();
            let panes = self.pane_registrations.lock();
            s2p.get(&surface_id)
                .and_then(|pid| panes.iter().find(|p| &p.pane_id == pid))
                .map(|p| p.is_primary)
                .unwrap_or(false)
        };
        let wake = if is_primary {
            crate::pacing::note_primary_game_commit();
            let period_ns = 1_000_000_000_000u64 / self.refresh_rate_millihertz.max(1) as u64;
            crate::pacing::note_primary_commit_ready(
                crate::pacing::clock_monotonic_ns(),
                period_ns,
            );
            if let Some(primary) = {
                let panes = self.pane_registrations.lock();
                panes
                    .iter()
                    .find(|p| p.is_primary)
                    .map(|p| p.pane_id.clone())
            } {
                if let Some(surface) = self.toplevel_surface_for_pane(&primary) {
                    self.sync_pointer_lock_for_surface(&surface);
                }
            }
            true
        } else if !self.host_game_mode {
            true
        } else {
            !crate::pacing::game_commit_fresh(std::time::Duration::from_millis(
                crate::pacing::PACING_IDLE_MS,
            ))
        };
        if wake && !crate::app::NESTED_REDRAW_PENDING.swap(true, Ordering::SeqCst) {
            if let Some(proxy) = crate::app::EVENT_LOOP_PROXY.get() {
                let _ = proxy.send_event(crate::app::EngineCommand::RedrawWindow(
                    self.window_id.clone(),
                ));
            } else {
                crate::app::NESTED_REDRAW_PENDING.store(false, Ordering::SeqCst);
            }
        }
    }

    /// Keep nested `wl_output` refresh in lockstep with the host monitor.
    pub fn set_output_refresh(&mut self, millihertz: u32) {
        let millihertz = millihertz.max(1);
        if millihertz == self.refresh_rate_millihertz {
            return;
        }
        self.refresh_rate_millihertz = millihertz;
        let mode = Mode {
            size: (self.target_size.0 as i32, self.target_size.1 as i32).into(),
            refresh: millihertz as i32,
        };
        self.output.change_current_state(
            Some(mode),
            None,
            None,
            None,
        );
        self.output.set_preferred(mode);
        info!(
            "[lotus-nest] nested wl_output refresh → {:.0}Hz",
            millihertz as f32 / 1000.0
        );
    }

    /// Dispatch frame done callbacks (`wl_callback.done`) for visible panes (and untagged surfaces).
    pub fn send_frame_callbacks(&self, timestamp_ms: u32) {
        let mut map = self.pending_frame_callbacks.lock().unwrap();
        let keys_to_drain: Vec<Option<String>> = map
            .keys()
            .filter(|k| match k {
                Some(pid) => !self.hidden_panes.contains(pid),
                None => true,
            })
            .cloned()
            .collect();
        for key in keys_to_drain {
            if let Some(cbs) = map.remove(&key) {
                for cb in cbs {
                    cb.done(timestamp_ms);
                }
            }
        }
    }

    /// Low-cadence frame callbacks for hidden panes marked `keep_alive_when_hidden`.
    pub fn send_keep_alive_frame_callbacks(&self, timestamp_ms: u32) {
        let mut map = self.pending_frame_callbacks.lock().unwrap();
        let keys_to_drain: Vec<Option<String>> = map
            .keys()
            .filter(|k| match k {
                Some(pid) => self.hidden_panes.contains(pid) && self.keep_alive_panes.contains(pid),
                None => false,
            })
            .cloned()
            .collect();
        for key in keys_to_drain {
            if let Some(cbs) = map.remove(&key) {
                for cb in cbs {
                    cb.done(timestamp_ms);
                }
            }
        }
    }

    pub fn has_hidden_keep_alive_panes(&self) -> bool {
        self.hidden_panes
            .iter()
            .any(|pid| self.keep_alive_panes.contains(pid))
    }

    /// Mark pending wp_presentation_feedback objects as presented (after host swap).
    /// `timestamp_ms` is ignored for the protocol clock — we use CLOCK_MONOTONIC.
    pub fn send_presentation_feedback(&mut self, _timestamp_ms: u32) {
        let time = monotonic_now();
        let min_period = std::time::Duration::from_nanos(
            1_000_000_000_000u64 / self.refresh_rate_millihertz.max(1) as u64,
        );
        let vrr = self
            .presentation_handoff
            .vrr_passthrough
            .load(std::sync::atomic::Ordering::SeqCst);
        let refresh = if vrr {
            Refresh::variable(min_period)
        } else {
            Refresh::fixed(min_period)
        };
        self.presentation_seq = self.presentation_seq.wrapping_add(1);
        let seq = self.presentation_seq;
        let feedbacks = self.presentation_handoff.take_latched();
        for feedback in feedbacks {
            feedback.presented(
                &self.output,
                time,
                refresh,
                seq,
                wp_presentation_feedback::Kind::Vsync,
            );
        }
    }

    fn vsync_fifo(&self) -> bool {
        !self
            .presentation_handoff
            .vrr_passthrough
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn wl_buffer_id(buffer: &RendererBuffer) -> u32 {
        buffer.id().protocol_id()
    }

    /// Pin a DMA-BUF until a newer frame is on screen.
    ///
    /// Returns `(seq, fresh)`. `fresh` is false when this commit reused the
    /// wl_buffer already at the tail of the hold list (damage-only). That image
    /// is still the latest frame, so it must not be queued again.
    fn track_dma_buffer(&mut self, surface_id: u32, buffer: RendererBuffer) -> (u64, bool) {
        if !self.vsync_fifo() {
            return (0, true);
        }
        let id = Self::wl_buffer_id(&buffer);
        let holds = self.buffer_holds.entry(surface_id).or_default();
        let same = holds
            .latest()
            .is_some_and(|existing| Self::wl_buffer_id(existing) == id);
        if same {
            return (holds.latest_seq(), false);
        }
        let fence_ok = crate::gl::retire_fence_signaled();
        let (seq, released) = holds.push_keeping(buffer, fence_ok);
        drop(released);
        (seq, true)
    }

    /// SHM pixels are copied at commit, and each commit is its own frame even
    /// when the client reuses one wl_buffer.
    fn track_shm_buffer(&mut self, surface_id: u32, buffer: RendererBuffer) -> u64 {
        if !self.vsync_fifo() {
            return 0;
        }
        self.buffer_holds
            .entry(surface_id)
            .or_default()
            .push_new(buffer)
    }

    /// VRR must not keep the locked-vsync pins or the client swapchain stalls.
    pub(crate) fn relax_vsync_pins_for_mailbox(&mut self) {
        if !self.vsync_fifo() && !self.buffer_holds.is_empty() {
            self.buffer_holds.clear();
        }
    }

    /// Buffers already scanned out, whose sample fence has signaled.
    /// The frame on screen and anything newer stay pinned.
    pub(crate) fn release_retired_holds(&mut self) {
        let fence_ok = crate::gl::retire_fence_signaled();
        for holds in self.buffer_holds.values_mut() {
            let _released = holds.release_older_than_displayed(fence_ok);
        }
    }

    /// Presenter skipped these seqs. Do not free the scanned-out buffer.
    pub(crate) fn release_skipped_holds(&mut self, surface_id: u32, seqs: &[u64]) {
        let Some(holds) = self.buffer_holds.get_mut(&surface_id) else {
            return;
        };
        let fence_ok = crate::gl::retire_fence_signaled();
        let _released = holds.release_skipped(seqs, fence_ok);
    }

    /// Drop wl_buffers strictly older than `seq`. The presented buffer stays pinned.
    pub(crate) fn release_presented_buffer(&mut self, surface_id: u32, seq: u64) {
        let Some(holds) = self.buffer_holds.get_mut(&surface_id) else {
            return;
        };
        let released = holds.release_before(seq);
        if !released.is_empty() {
            log::trace!(
                "[lotus-nest] vsync released {} buffer(s) on surface {} older than seq {}",
                released.len(),
                surface_id,
                seq
            );
        }
    }

    fn surface_is_primary(&self, surface: &WlSurface) -> bool {
        let sid = unique_surface_id(surface);
        let Some(pane_id) = self.surface_to_pane.lock().get(&sid).cloned() else {
            return false;
        };
        self.pane_registrations
            .lock()
            .iter()
            .find(|p| p.pane_id == pane_id)
            .map(|p| p.is_primary)
            .unwrap_or(false)
    }

    fn emit_cursor(&self, cursor: NestedCursor) {
        // NEVER call seat.get_pointer() here — `cursor_image` runs while smithay
        // already holds the pointer lock; re-entering deadlocks the nested loop
        // (Xwayland freezes → Overwatch never maps / XIO timeouts).
        let focus_primary = self
            .last_pointer_focus
            .as_ref()
            .map(|s| self.surface_is_primary(s))
            .unwrap_or(false);
        // Cursor-role commits can arrive while Discord briefly holds seat focus;
        // still attribute to the game when the cursor surface belongs to X11/primary.
        let cursor_from_primary = self
            .current_cursor_surface
            .as_ref()
            .is_some_and(|s| self.cursor_surface_from_primary_client(s));
        let from_primary = focus_primary || cursor_from_primary;
        let _ = self.event_sender.send(WaylandEvent::CursorChanged(cursor.clone()));
        if let Some(proxy) = crate::app::EVENT_LOOP_PROXY.get() {
            let _ = proxy.send_event(crate::app::EngineCommand::NestedCursor {
                window_id: self.window_id.clone(),
                cursor,
                from_primary,
            });
        }
    }

    /// True when `surface`'s Wayland client also owns an X11/primary game window.
    fn cursor_surface_from_primary_client(&self, surface: &WlSurface) -> bool {
        let Some(client) = surface.client() else {
            return false;
        };
        for x11 in self.x11_surfaces.values() {
            if let Some(wl) = x11.wl_surface() {
                if wl.client().is_some_and(|c| c == client) {
                    return true;
                }
            }
        }
        // Tagged nest clients on the primary pane (non-X11 game paths).
        if let Some(cs) = client.get_data::<ClientState>() {
            if let Some(ref pane_id) = cs.pane_id {
                let panes = self.pane_registrations.lock();
                if panes
                    .iter()
                    .any(|p| p.is_primary && p.pane_id.as_str() == pane_id.as_str())
                {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn emit_pointer_lock(&mut self, active: bool) {
        if self.last_emitted_pointer_lock == active {
            return;
        }
        self.last_emitted_pointer_lock = active;
        if let Some(proxy) = crate::app::EVENT_LOOP_PROXY.get() {
            let _ = proxy.send_event(crate::app::EngineCommand::NestedPointerLock {
                window_id: self.window_id.clone(),
                active,
            });
        }
    }

    fn sync_pointer_lock_for_surface(&mut self, surface: &WlSurface) {
        let status = if let Some(pointer) = self.seat.get_pointer() {
            with_pointer_constraint(surface, &pointer, |constraint| match constraint {
                Some(c) if c.is_active() => 1,
                Some(_) => 0,
                None => -1,
            })
        } else {
            -1
        };
        match status {
            1 => self.emit_pointer_lock(true),
            _ => {
                if !self.host_game_mode
                    || (self.host_game_mode
                        && self.last_pointer_focus.as_ref() == Some(surface)
                        && self.surface_is_primary(surface))
                {
                    self.emit_pointer_lock(false);
                }
            }
        }
    }

    fn take_frame_callbacks(
        surface: &WlSurface,
        surface_to_pane: &Arc<parking_lot::Mutex<HashMap<u32, String>>>,
        pending: &Arc<Mutex<HashMap<Option<String>, Vec<WlCallback>>>>,
    ) {
        let sid = unique_surface_id(surface);
        let pane_id = surface_to_pane.lock().get(&sid).cloned();
        with_states(surface, |states| {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let current = attrs.current();
            if !current.frame_callbacks.is_empty() {
                let mut map = pending.lock().unwrap();
                map.entry(pane_id)
                    .or_default()
                    .extend(std::mem::take(&mut current.frame_callbacks));
            }
        });
    }

    /// True for a pointer-sized buffer that does not yet have a shell or cursor role.
    /// GTK's cursor surface is committed in this state, one request before set_cursor.
    fn is_unroled_pointer_buffer(surface: &WlSurface) -> bool {
        if smithay::wayland::compositor::get_role(surface).is_some() {
            return false;
        }
        with_renderer_surface_state(surface, |state| {
            let wl_buf = state.buffer()?;
            if let Ok(dmabuf) = smithay::wayland::dmabuf::get_dmabuf(wl_buf) {
                let w = dmabuf.width().max(0) as u32;
                let h = dmabuf.height().max(0) as u32;
                return Some(w > 0 && h > 0 && w <= 128 && h <= 128);
            }
            smithay::wayland::shm::with_buffer_contents(wl_buf, |_ptr, _len, data| {
                let w = data.width.max(0) as u32;
                let h = data.height.max(0) as u32;
                w > 0 && h > 0 && w <= 128 && h <= 128
            })
            .ok()
        })
        .flatten()
        .unwrap_or(false)
    }

    /// Read SHM cursor pixels + hotspot into a host-ready `NestedCursor::Custom`.
    fn cursor_from_surface(surface: &WlSurface) -> Option<NestedCursor> {
        let hotspot = with_states(surface, |states| {
            states
                .data_map
                .get::<CursorImageSurfaceData>()
                .and_then(|m| m.lock().ok())
                .map(|attrs| attrs.hotspot)
                .unwrap_or_else(|| (0, 0).into())
        });

        with_renderer_surface_state(surface, |state| {
            let wl_buf = state.buffer()?;
            let shm = smithay::wayland::shm::with_buffer_contents(wl_buf, |ptr, _len, data| {
                use wayland_server::protocol::wl_shm;
                let width = data.width.max(0) as u32;
                let height = data.height.max(0) as u32;
                if width == 0 || height == 0 || width > 2048 || height > 2048 {
                    return None;
                }
                let stride = data.stride.max(0) as usize;
                let src = unsafe {
                    std::slice::from_raw_parts(
                        ptr.offset(data.offset as isize),
                        stride.saturating_mul(height as usize),
                    )
                };
                // wl_shm Argb8888/Xrgb8888 are little-endian → memory order B,G,R,A.
                let mut rgba = Vec::with_capacity((width * height * 4) as usize);
                for y in 0..height as usize {
                    let row = &src[y * stride..];
                    for x in 0..width as usize {
                        let i = x * 4;
                        if i + 3 >= row.len() {
                            break;
                        }
                        let (b, g, r, a) = (row[i], row[i + 1], row[i + 2], row[i + 3]);
                        let a = match data.format {
                            wl_shm::Format::Xrgb8888 => 255,
                            _ => a,
                        };
                        rgba.extend_from_slice(&[r, g, b, a]);
                    }
                }
                Some((rgba, width as u16, height as u16))
            })
            .ok()
            .flatten()?;

            let (rgba, width, height) = shm;
            // 1×1 or fully transparent = Wine/Xwayland "hide cursor" without set_cursor(None).
            if width <= 1 && height <= 1 {
                return Some(NestedCursor::Hidden);
            }
            if rgba.len() >= 4 && rgba.chunks_exact(4).all(|px| px[3] == 0) {
                return Some(NestedCursor::Hidden);
            }
            let hotspot_x = (hotspot.x.max(0) as u16).min(width.saturating_sub(1));
            let hotspot_y = (hotspot.y.max(0) as u16).min(height.saturating_sub(1));
            Some(NestedCursor::Custom {
                rgba,
                width,
                height,
                hotspot_x,
                hotspot_y,
            })
        })
        .flatten()
    }

    pub fn set_pane_keep_alive(&mut self, pane_id: &str, keep_alive: bool) {
        if keep_alive {
            self.keep_alive_panes.insert(pane_id.to_string());
        } else {
            self.keep_alive_panes.remove(pane_id);
        }
    }

    pub fn set_pane_virtual_seat(&mut self, pane_id: &str, enabled: bool) {
        let _ = (pane_id, enabled);
    }

    pub fn send_pane_activity_heartbeat(&mut self, pane_id: &str, x: f64, y: f64) {
        let Some(surface) = self.toplevel_surface_for_pane(pane_id) else {
            return;
        };
        let Some(pointer) = self
            .virtual_seats
            .get(pane_id)
            .and_then(|v| v.seat.get_pointer())
            .or_else(|| {
                if !self.host_game_mode {
                    self.seat.get_pointer()
                } else {
                    None
                }
            })
        else {
            return;
        };
        let now_ms = self.now_ms();
        let origin = Point::from((0.0, 0.0));
        if let Some(v) = self.virtual_seats.get_mut(pane_id) {
            v.last_pointer_focus = Some(surface.clone());
        } else {
            self.last_pointer_focus = Some(surface.clone());
        }
        for (px, py) in [(x, y), (x + 1.0, y), (x, y)] {
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            pointer.motion(
                self,
                Some((surface.clone(), origin)),
                &smithay::input::pointer::MotionEvent {
                    location: Point::from((px, py)),
                    serial,
                    time: now_ms,
                },
            );
            pointer.frame(self);
        }
    }

    fn set_focus_surface_for_pane(&mut self, pane_id: &str, surface: Option<WlSurface>) {
        if let Some(vseat) = self.virtual_seats.get_mut(pane_id) {
            vseat.focused_surface = surface.clone();
            let seat = vseat.seat.clone();
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            let data_client = surface.as_ref().and_then(|s| s.client());
            let dh = self.display_handle.clone();
            set_data_device_focus(&dh, &seat, data_client);
            if let Some(keyboard) = seat.get_keyboard() {
                keyboard.set_focus(self, surface, serial);
            }
        } else {
            self.set_focus_surface(surface);
        }
    }

    /// Keyboard (+ data-device) focus only.
    ///
    /// Must not move the pointer or rewrite `last_pointer_focus`. Teleporting to
    /// (0,0) on every `focus_pane` left GTK/ptyxis with a dead keyboard while
    /// mouse still worked — VTE never kept real key focus after the fake enter.
    pub fn set_focus_surface(&mut self, surface: Option<WlSurface>) {
        self.focused_surface = surface.clone();
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        let data_client = surface.as_ref().and_then(|s| s.client());
        let dh = self.display_handle.clone();
        set_data_device_focus(&dh, &self.seat, data_client);
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, surface, serial);
        }
    }

    /// Keyboard focus for a pane's toplevel surface.
    pub fn focus_keyboard_pane(&mut self, pane_id: &str) {
        let Some(surface) = self.toplevel_surface_for_pane(pane_id) else {
            return;
        };
        self.set_focus_surface_for_pane(pane_id, Some(surface));
    }

    pub fn clear_keyboard_focus(&mut self) {
        self.focused_surface = None;
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        let dh = self.display_handle.clone();
        set_data_device_focus(&dh, &self.seat, None);
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, None, serial);
        }
    }

    pub fn clear_pointer_focus(&mut self) {
        self.last_pointer_focus = None;
        if let Some(pointer) = self.seat.get_pointer() {
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            let location = pointer.current_location();
            let now_ms = self.now_ms();
            pointer.motion(
                self,
                None,
                &smithay::input::pointer::MotionEvent {
                    location,
                    serial,
                    time: now_ms,
                },
            );
            pointer.frame(self);
        }
        if !self.host_game_mode {
            let vpointers: Vec<_> = self
                .virtual_seats
                .values_mut()
                .filter_map(|v| {
                    if v.last_pointer_focus.take().is_some() {
                        v.seat.get_pointer()
                    } else {
                        None
                    }
                })
                .collect();
            for pointer in vpointers {
                let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                let location = pointer.current_location();
                let now_ms = self.now_ms();
                pointer.motion(
                    self,
                    None,
                    &smithay::input::pointer::MotionEvent {
                        location,
                        serial,
                        time: now_ms,
                    },
                );
                pointer.frame(self);
            }
        }
    }

    /// Deactivate active pointer-constraints on the primary/game surface and
    /// notify the host that the pointer is honestly unlocked.
    pub fn deactivate_primary_pointer_constraints(&mut self) {
        if let (Some(pointer), Some(primary_id)) = (
            self.seat.get_pointer(),
            {
                let panes = self.pane_registrations.lock();
                panes
                    .iter()
                    .find(|p| p.is_primary)
                    .map(|p| p.pane_id.clone())
            },
        ) {
            if let Some(surface) = self.toplevel_surface_for_pane(&primary_id) {
                with_pointer_constraint(&surface, &pointer, |constraint| {
                    if let Some(c) = constraint {
                        if c.is_active() {
                            c.deactivate();
                        }
                    }
                });
            }
        }
        self.emit_pointer_lock(false);
    }

    /// Re-seat the primary pointer after overlay→game (F12).
    ///
    /// Enters the game surface at a safe interior coordinate and reflects the
    /// live `zwp_pointer_constraints` state honestly (never fabricates a grab
    /// when no constraint exists).
    pub fn reactivate_primary_pointer_constraints(&mut self) {
        if !self.host_game_mode {
            return;
        }
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let primary_id = {
            let panes = self.pane_registrations.lock();
            panes
                .iter()
                .find(|p| p.is_primary)
                .map(|p| p.pane_id.clone())
        };
        let Some(pane_id) = primary_id else {
            return;
        };
        let Some(surface) = self.toplevel_surface_for_pane(&pane_id) else {
            return;
        };
        let (nw, nh) = (
            self.target_size.0.max(1) as f64,
            self.target_size.1.max(1) as f64,
        );
        let location = clamp_interior_pointer_pos(self.last_primary_pointer_pos, nw, nh);
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        let now_ms = self.now_ms();
        let surface_origin = Point::from((0.0, 0.0));
        self.last_pointer_focus = Some(surface.clone());
        self.last_primary_pointer_pos = Some(location);
        pointer.motion(
            self,
            Some((surface.clone(), surface_origin)),
            &smithay::input::pointer::MotionEvent {
                location,
                serial,
                time: now_ms,
            },
        );
        let mut activated = false;
        with_pointer_constraint(&surface, &pointer, |constraint| {
            if let Some(c) = constraint {
                if !c.is_active() {
                    c.activate();
                }
                activated = c.is_active();
            }
        });
        pointer.frame(self);
        self.emit_pointer_lock(activated);
    }

    /// Drop seat focus if it currently points at a surface owned by `pane_id`.
    pub fn clear_focus_if_pane(&mut self, pane_id: &str) {
        let focused_on_pane = self.focused_surface.as_ref().and_then(|s| {
            let sid = unique_surface_id(s);
            self.surface_to_pane
                .lock()
                .get(&sid)
                .map(|p| p.as_str() == pane_id)
        });
        if focused_on_pane == Some(true) {
            self.clear_keyboard_focus();
            self.clear_pointer_focus();
        }
    }

    pub fn unregister_pane(&mut self, pane_id: &str) {
        self.clear_focus_if_pane(pane_id);
        self.dismiss_popups_for_pane(pane_id, false);
        self.keep_alive_panes.remove(pane_id);
        self.pane_toplevel_stacks.remove(pane_id);
        self.pane_registrations
            .lock()
            .retain(|p| p.pane_id != pane_id);
        self.surface_to_pane
            .lock()
            .retain(|_, pid| pid.as_str() != pane_id);
    }

    /// Map/unmap + Activated bits for a pane. Overlay panes stay deactivated while
    /// `host_game_mode` so Chromium/Discord keep emitting session-bus Notify.
    /// Panes with `keep_alive_when_hidden` never receive `Suspended`, and panes
    /// with an independent virtual seat retain `Activated` across hide/show.
    pub fn set_pane_visible(&mut self, pane_id: &str, visible: bool) {
        if visible {
            self.hidden_panes.remove(pane_id);
        } else {
            self.hidden_panes.insert(pane_id.to_string());
        }
        let keep_alive = self.keep_alive_panes.contains(pane_id);
        let has_virtual_seat = self.virtual_seats.contains_key(pane_id);
        let is_primary = {
            let panes = self.pane_registrations.lock();
            panes
                .iter()
                .find(|p| p.pane_id == pane_id)
                .map(|p| p.is_primary)
                .unwrap_or(false)
        };
        let allow_activated = if has_virtual_seat {
            true
        } else {
            visible && (is_primary || !self.host_game_mode)
        };
        if let Some(stack) = self.pane_toplevel_stacks.get(pane_id) {
            for &top_id in stack {
                if let Some(top) = self.toplevel_surfaces.get(&top_id) {
                    top.with_pending_state(|s| {
                        if visible || keep_alive {
                            s.states.unset(xdg_toplevel::State::Suspended);
                        } else {
                            s.states.set(xdg_toplevel::State::Suspended);
                        }
                        if allow_activated {
                            s.states.set(xdg_toplevel::State::Activated);
                        } else {
                            s.states.unset(xdg_toplevel::State::Activated);
                        }
                    });
                    top.send_configure();
                }
            }
        }
        // X11 activated bit (Wine); Suspended has no direct X11 equivalent here.
        let s2p = self.surface_to_pane.lock();
        let x11_ids: Vec<u32> = self
            .x11_surfaces
            .keys()
            .filter(|id| s2p.get(id).map(|p| p.as_str()) == Some(pane_id))
            .copied()
            .collect();
        drop(s2p);
        for sid in x11_ids {
            if let Some(window) = self.x11_surfaces.get(&sid) {
                let _ = window.set_activated(allow_activated);
            }
        }
        if !visible {
            self.dismiss_popups_for_pane(pane_id, false);
            if !has_virtual_seat {
                self.clear_focus_if_pane(pane_id);
            }
        }
    }

    /// Clear xdg Suspended without changing Activated — used when leaving game mode
    /// so Chromium/Discord resume their compositor after a long throttled stretch.
    pub fn unsuspend_pane(&mut self, pane_id: &str) {
        if let Some(stack) = self.pane_toplevel_stacks.get(pane_id) {
            for &top_id in stack {
                if let Some(top) = self.toplevel_surfaces.get(&top_id) {
                    top.with_pending_state(|s| {
                        s.states.unset(xdg_toplevel::State::Suspended);
                        s.states.set(xdg_toplevel::State::TiledLeft);
                        s.states.set(xdg_toplevel::State::TiledRight);
                        s.states.set(xdg_toplevel::State::TiledTop);
                        s.states.set(xdg_toplevel::State::TiledBottom);
                    });
                    top.send_configure();
                }
            }
        }
    }

    /// Tell a pane's clients they are (or are not) the activated / focused window.
    /// Discord gates desktop notifications on this.
    pub fn set_pane_activated(&mut self, pane_id: &str, activated: bool) {
        if !activated {
            self.dismiss_popups_for_pane(pane_id, false);
        }
        if let Some(stack) = self.pane_toplevel_stacks.get(pane_id) {
            for &top_id in stack {
                if let Some(top) = self.toplevel_surfaces.get(&top_id) {
                    top.with_pending_state(|s| {
                        // Keep tiled bits sticky so Discord never re-enables CSD resize.
                        s.states.set(xdg_toplevel::State::TiledLeft);
                        s.states.set(xdg_toplevel::State::TiledRight);
                        s.states.set(xdg_toplevel::State::TiledTop);
                        s.states.set(xdg_toplevel::State::TiledBottom);
                        if activated {
                            s.states.set(xdg_toplevel::State::Activated);
                            s.states.unset(xdg_toplevel::State::Suspended);
                        } else {
                            s.states.unset(xdg_toplevel::State::Activated);
                        }
                    });
                    top.send_configure();
                }
            }
        }
        let s2p = self.surface_to_pane.lock();
        let x11_ids: Vec<u32> = self
            .x11_surfaces
            .keys()
            .filter(|id| s2p.get(id).map(|p| p.as_str()) == Some(pane_id))
            .copied()
            .collect();
        drop(s2p);
        for sid in x11_ids {
            if let Some(window) = self.x11_surfaces.get(&sid) {
                let _ = window.set_activated(activated);
            }
        }
    }

    fn toplevel_declared_min_size(surface: &WlSurface) -> (u32, u32) {
        with_states(surface, |states| {
            let mut cached = states.cached_state.get::<SurfaceCachedState>();
            let m = cached.current().min_size;
            (m.w.max(0) as u32, m.h.max(0) as u32)
        })
    }

    fn pane_dock_info(&self, pane_id: &str) -> Option<((u32, u32), bool, bool)> {
        let panes = self.pane_registrations.lock();
        panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .map(|p| (p.target_size, p.is_primary, p.follow_dock))
    }

    fn configure_size_for_toplevel(
        &self,
        pane_id: &str,
        surface: &WlSurface,
        dock_size: (u32, u32),
    ) -> (u32, u32) {
        if let Some((_, is_primary, follow_dock)) = self.pane_dock_info(pane_id) {
            if !is_primary && follow_dock {
                let min_size = Self::toplevel_declared_min_size(surface);
                return aspect_matched_configure_size(dock_size, min_size);
            }
        }
        dock_size
    }

    fn pane_target_size(&self, pane_id: &str) -> (u32, u32) {
        if let Some(stack) = self.pane_toplevel_stacks.get(pane_id) {
            if let Some(&top_id) = stack.last() {
                if let Some(&cfg) = self.last_toplevel_configure.get(&top_id) {
                    return cfg;
                }
            }
        }
        let panes = self.pane_registrations.lock();
        panes
            .iter()
            .find(|p| p.pane_id == pane_id)
            .map(|p| p.target_size)
            .unwrap_or(self.target_size)
    }

    fn surface_buffer_dims(surface: &WlSurface) -> Option<(u32, u32)> {
        with_renderer_surface_state(surface, |state| {
            let wl_buf = state.buffer()?;
            if let Ok(dmabuf) = smithay::wayland::dmabuf::get_dmabuf(wl_buf) {
                Some((dmabuf.width().max(0) as u32, dmabuf.height().max(0) as u32))
            } else {
                smithay::wayland::shm::with_buffer_contents(wl_buf, |_ptr, _len, data| {
                    (data.width.max(0) as u32, data.height.max(0) as u32)
                })
                .ok()
            }
        })
        .flatten()
    }

    fn subsurface_offset_and_pane(&self, surface: &WlSurface) -> Option<(i32, i32, String)> {
        let mut off_x = 0i32;
        let mut off_y = 0i32;
        let mut cur = surface.clone();
        let mut depth = 0usize;
        while let Some(parent) = get_parent(&cur) {
            let loc = with_states(&cur, |states| {
                let mut cached = states.cached_state.get::<SubsurfaceCachedState>();
                let cur_loc = cached.current().location;
                let pend_loc = cached.pending().location;
                if cur_loc != (0, 0).into() {
                    (cur_loc.x, cur_loc.y)
                } else {
                    (pend_loc.x, pend_loc.y)
                }
            });
            off_x = off_x.saturating_add(loc.0);
            off_y = off_y.saturating_add(loc.1);
            cur = parent;
            depth += 1;
            if depth >= 32 {
                break;
            }
        }
        let root_id = unique_surface_id(&cur);
        let (base_x, base_y) = if let Some(rec) = self.popup_records.get(&root_id) {
            rec.render_origin()
        } else {
            (0, 0)
        };
        off_x = off_x.saturating_add(base_x);
        off_y = off_y.saturating_add(base_y);

        let pane_id = self
            .surface_to_pane
            .lock()
            .get(&root_id)
            .cloned()
            .or_else(|| {
                surface
                    .client()
                    .and_then(|c| c.get_data::<ClientState>().and_then(|cs| cs.pane_id.clone()))
            })
            .or_else(|| {
                self.pane_registrations
                    .lock()
                    .iter()
                    .find(|p| p.is_primary)
                    .map(|p| p.pane_id.clone())
            })?;
        Some((off_x, off_y, pane_id))
    }

    fn window_geometry_offset(surface: &WlSurface) -> (i32, i32) {
        with_states(surface, |states| {
            let mut cached = states.cached_state.get::<SurfaceCachedState>();
            cached
                .current()
                .geometry
                .map(|g| (g.loc.x, g.loc.y))
                .unwrap_or((0, 0))
        })
    }

    fn window_geometry_rect(surface: &WlSurface) -> Option<(i32, i32, u32, u32)> {
        with_states(surface, |states| {
            let mut cached = states.cached_state.get::<SurfaceCachedState>();
            cached.current().geometry.and_then(|g| {
                if g.size.w > 0 && g.size.h > 0 {
                    Some((g.loc.x, g.loc.y, g.size.w as u32, g.size.h as u32))
                } else {
                    None
                }
            })
        })
    }

    fn surface_accepts_pointer_at(surface: &WlSurface, local_x: f64, local_y: f64) -> bool {
        with_states(surface, |states| {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            match &attrs.current().input_region {
                None => true,
                Some(region) => region.contains((local_x.floor() as i32, local_y.floor() as i32)),
            }
        })
    }

    fn clear_pointer_focus_if_matches(&mut self, surface_id: u32) {
        if self
            .last_pointer_focus
            .as_ref()
            .is_some_and(|s| unique_surface_id(s) == surface_id)
        {
            self.last_pointer_focus = None;
        }
        for v in self.virtual_seats.values_mut() {
            if v.last_pointer_focus
                .as_ref()
                .is_some_and(|s| unique_surface_id(s) == surface_id)
            {
                v.last_pointer_focus = None;
            }
        }
    }

    fn subsurface_has_popup_ancestor(&self, surface: &WlSurface) -> bool {
        let mut cur = surface.clone();
        for _ in 0..32 {
            let Some(parent) = get_parent(&cur) else {
                return false;
            };
            if self.popup_records.contains_key(&unique_surface_id(&parent)) {
                return true;
            }
            cur = parent;
        }
        false
    }

    fn request_pane_redraw(&self, pane_id: &str) {
        crate::app::NESTED_REDRAW_GEN.fetch_add(1, Ordering::SeqCst);
        let is_primary = {
            let panes = self.pane_registrations.lock();
            panes
                .iter()
                .find(|p| p.pane_id == pane_id)
                .map(|p| p.is_primary)
                .unwrap_or(false)
        };
        let wake = is_primary
            || !self.host_game_mode
            || !crate::pacing::game_commit_fresh(std::time::Duration::from_millis(
                crate::pacing::PACING_IDLE_MS,
            ));
        if wake && !crate::app::NESTED_REDRAW_PENDING.swap(true, Ordering::SeqCst) {
            if let Some(proxy) = crate::app::EVENT_LOOP_PROXY.get() {
                let _ = proxy.send_event(crate::app::EngineCommand::RedrawWindow(
                    self.window_id.clone(),
                ));
            } else {
                crate::app::NESTED_REDRAW_PENDING.store(false, Ordering::SeqCst);
            }
        }
    }

    fn toplevel_surface_for_pane(&self, pane_id: &str) -> Option<WlSurface> {
        if let Some(stack) = self.pane_toplevel_stacks.get(pane_id) {
            for &top_id in stack.iter().rev() {
                if let Some(surf) = self.known_surfaces.get(&top_id) {
                    if surf.alive() {
                        return Some(surf.clone());
                    }
                }
            }
        }
        let panes = self.pane_registrations.lock();
        let reg = panes.iter().find(|p| p.pane_id == pane_id)?;
        let sid = reg.active_surface_id.load(Ordering::SeqCst);
        let sid = if sid != u32::MAX {
            sid
        } else {
            reg.surface_id.load(Ordering::SeqCst)
        };
        if sid == u32::MAX {
            return None;
        }
        self.known_surfaces.get(&sid).filter(|s| s.alive()).cloned()
    }

    fn hit_test_subsurfaces(
        &self,
        pane_id: &str,
        x: f64,
        y: f64,
        popup_children_only: bool,
    ) -> Option<(WlSurface, Point<f64, Logical>, bool)> {
        for &sid in self.subsurface_order.iter().rev() {
            let Some(rec) = self.subsurface_records.get(&sid) else {
                continue;
            };
            if rec.pane_id != pane_id
                || !rec.mapped
                || !rec.surface.alive()
                || rec.width == 0
                || rec.height == 0
            {
                continue;
            }
            if self.subsurface_has_popup_ancestor(&rec.surface) != popup_children_only {
                continue;
            }
            let (rx, ry) = self
                .subsurface_offset_and_pane(&rec.surface)
                .map(|(sx, sy, _)| (sx, sy))
                .unwrap_or((rec.x, rec.y));
            let rw = rec.width as i32;
            let rh = rec.height as i32;
            if point_in_surface_rect(x, y, rx, ry, rw, rh) {
                let fx = rx as f64;
                let fy = ry as f64;
                if Self::surface_accepts_pointer_at(&rec.surface, x - fx, y - fy) {
                    return Some((rec.surface.clone(), Point::from((fx, fy)), true));
                }
            }
        }
        None
    }

    /// Resolve `(target_surface, surface_origin, is_popup)` for pointer coordinates in `pane_id`.
    fn pointer_target_for_pane(
        &self,
        pane_id: &str,
        x: f64,
        y: f64,
    ) -> Option<(WlSurface, Point<f64, Logical>, bool)> {
        if let Some(hit) = self.hit_test_subsurfaces(pane_id, x, y, true) {
            return Some(hit);
        }
        for &pid in self.popup_order.iter().rev() {
            let Some(rec) = self.popup_records.get(&pid) else {
                continue;
            };
            if rec.pane_id != pane_id || !rec.mapped || rec.dismissed || !rec.surface.alive() {
                continue;
            }
            let (rx, ry) = rec.render_origin();
            let (rw, rh) = rec.hit_size();
            if point_in_surface_rect(x, y, rx, ry, rw, rh) {
                let fx = rx as f64;
                let fy = ry as f64;
                let wl = rec.surface.wl_surface();
                if Self::surface_accepts_pointer_at(wl, x - fx, y - fy) {
                    return Some((wl.clone(), Point::from((fx, fy)), true));
                }
            }
        }
        if let Some(hit) = self.hit_test_subsurfaces(pane_id, x, y, false) {
            return Some(hit);
        }
        self.toplevel_surface_for_pane(pane_id)
            .map(|surf| (surf, Point::from((0.0, 0.0)), false))
    }

    fn has_active_grabbed_popup(&self, pane_id: &str) -> bool {
        self.popup_records.values().any(|rec| {
            rec.pane_id == pane_id && rec.grabbed && !rec.dismissed && rec.surface.alive()
        })
    }

    /// Dismiss active popups on `pane_id` from top-most to bottom-most.
    /// Returns `true` if at least one popup was dismissed.
    pub fn dismiss_popups_for_pane(&mut self, pane_id: &str, grabbed_only: bool) -> bool {
        let to_dismiss: Vec<u32> = self
            .popup_order
            .iter()
            .rev()
            .copied()
            .filter(|id| {
                self.popup_records.get(id).is_some_and(|rec| {
                    rec.pane_id == pane_id
                        && !rec.dismissed
                        && (!grabbed_only || rec.grabbed)
                })
            })
            .collect();
        if to_dismiss.is_empty() {
            return false;
        }
        let mut dismissed_any = false;
        let mut dismissed_ids = Vec::new();
        for pid in to_dismiss {
            if let Some(rec) = self.popup_records.get_mut(&pid) {
                if rec.surface.alive() {
                    rec.surface.send_popup_done();
                }
                rec.dismissed = true;
                rec.mapped = false;
                dismissed_any = true;
                dismissed_ids.push(pid);
                let _ = self.event_sender.send(WaylandEvent::PopupUnmapped {
                    pane_id: pane_id.to_string(),
                    surface_id: pid,
                });
            }
        }
        for pid in dismissed_ids {
            self.clear_pointer_focus_if_matches(pid);
        }
        if dismissed_any {
            self.request_pane_redraw(pane_id);
        }
        dismissed_any
    }

    pub fn dismiss_all_grabbed_popups_except(&mut self, keep_pane_id: Option<&str>) {
        let panes_to_dismiss: Vec<String> = {
            let mut list = Vec::new();
            for rec in self.popup_records.values() {
                if rec.grabbed
                    && !rec.dismissed
                    && keep_pane_id != Some(rec.pane_id.as_str())
                    && !list.contains(&rec.pane_id)
                {
                    list.push(rec.pane_id.clone());
                }
            }
            list
        };
        for pid in panes_to_dismiss {
            self.dismiss_popups_for_pane(&pid, true);
        }
    }

    fn cleanup_popup(&mut self, surface_id: u32) {
        self.popup_order.retain(|&id| id != surface_id);
        self.known_surfaces.remove(&surface_id);
        self.surface_to_pane.lock().remove(&surface_id);
        self.buffer_holds.remove(&surface_id);
        self.last_toplevel_configure.remove(&surface_id);
        self.clear_pointer_focus_if_matches(surface_id);
        let Some(rec) = self.popup_records.remove(&surface_id) else {
            return;
        };
        if self
            .focused_surface
            .as_ref()
            .is_some_and(|s| unique_surface_id(s) == surface_id)
        {
            let fallback = self.toplevel_surface_for_pane(&rec.pane_id);
            self.set_focus_surface(fallback);
        }
        let _ = self.event_sender.send(WaylandEvent::PopupDestroyed {
            pane_id: rec.pane_id.clone(),
            surface_id,
        });
        self.request_pane_redraw(&rec.pane_id);
        debug!(
            "[lotus-nest] popup surface {} cleaned up on pane '{}'",
            surface_id, rec.pane_id
        );
    }

    fn now_ms(&self) -> u32 {
        (crate::pacing::clock_monotonic_ns() / 1_000_000) as u32
    }

    /// Docked slot configure: size hint + fully tiled so Chromium/Electron disable
    /// CSD resize borders (otherwise edge/stale clicks become nwse-resize grabs).
    /// Never Maximized — Chromium treats that as fill-wl_output.
    fn set_docked_toplevel_states(
        states: &mut smithay::wayland::shell::xdg::ToplevelState,
        size: (u32, u32),
        activated: bool,
    ) {
        states.size = Some((size.0 as i32, size.1 as i32).into());
        states.states.set(xdg_toplevel::State::TiledLeft);
        states.states.set(xdg_toplevel::State::TiledRight);
        states.states.set(xdg_toplevel::State::TiledTop);
        states.states.set(xdg_toplevel::State::TiledBottom);
        if activated {
            states.states.set(xdg_toplevel::State::Activated);
        } else {
            states.states.unset(xdg_toplevel::State::Activated);
        }
    }

    /// Push an xdg_toplevel configure for a pane so the client matches `target_size`
    /// (scaled up aspect-matched for non-primary `follow_dock` overlays whose `min_size`
    /// exceeds the dock rect).
    pub fn reconfigure_pane_size(&mut self, pane_id: &str, width: u32, height: u32) {
        let is_primary = self
            .pane_dock_info(pane_id)
            .map(|(_, primary, _)| primary)
            .unwrap_or(false);
        let allow_activated =
            is_primary || !self.host_game_mode || self.virtual_seats.contains_key(pane_id);
        if let Some(top_ids) = self.pane_toplevel_stacks.get(pane_id).cloned() {
            for top_id in top_ids {
                if let Some(top) = self.toplevel_surfaces.get(&top_id).cloned() {
                    let cfg = self.configure_size_for_toplevel(
                        pane_id,
                        top.wl_surface(),
                        (width, height),
                    );
                    self.last_toplevel_configure.insert(top_id, cfg);
                    top.with_pending_state(|s| {
                        Self::set_docked_toplevel_states(s, cfg, allow_activated);
                    });
                    top.send_configure();
                }
            }
        }
        if let Some(ref _xwm) = self.xwm {
            let s2p = self.surface_to_pane.lock();
            for (&sid, surface) in &self.x11_surfaces {
                if s2p.get(&sid) == Some(&pane_id.to_string()) {
                    let _ = surface.configure(Some(smithay::utils::Rectangle::new(
                        (0, 0).into(),
                        (width as i32, height as i32).into(),
                    )));
                }
            }
        }
    }

    /// Focus a pane's active surface (popup if hovered over its rect, else toplevel)
    /// and deliver pointer motion in one event-loop tick.
    ///
    /// Smithay's focus tuple is `(surface, surface_origin_in_global_space)`. Toplevel
    /// surfaces originate at `(0,0)`; popups originate at their positioned `(rx, ry)`
    /// offset in pane-local logical coordinates so Smithay computes `location - origin`.
    pub fn dispatch_pointer_motion_to_pane(&mut self, pane_id: &str, x: f64, y: f64) {
        let Some((surface, surface_origin, _is_popup)) = self.pointer_target_for_pane(pane_id, x, y)
        else {
            return;
        };
        let has_vseat = self.virtual_seats.contains_key(pane_id);
        if let Some(v) = self.virtual_seats.get_mut(pane_id) {
            v.last_pointer_focus = Some(surface.clone());
        } else {
            // Record before motion — cursor_image may fire during enter and must not
            // call back into PointerHandle.
            self.last_pointer_focus = Some(surface.clone());
        }
        // Pointer focus only — keyboard focus is sticky (set on click / key route).
        // Hover must not steal seat keyboard focus from the click-focused surface.
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        let now_ms = self.now_ms();
        let location = Point::from((x, y));
        let allow_constraints = !has_vseat && self.host_game_mode && self.surface_is_primary(&surface);
        if self.surface_is_primary(&surface) {
            self.last_primary_pointer_pos = Some(location);
        }
        let pointer = if let Some(v) = self.virtual_seats.get(pane_id) {
            v.seat.get_pointer()
        } else {
            self.seat.get_pointer()
        };
        if let Some(pointer) = pointer {
            let focus = Some((surface.clone(), surface_origin));
            pointer.motion(
                self,
                focus,
                &smithay::input::pointer::MotionEvent {
                    location,
                    serial,
                    time: now_ms,
                },
            );
            pointer.frame(self);
        }
        if allow_constraints {
            // Reflect client lock/unlock only — do not force-activate here.
            // Blind activate() on every motion re-armed OW/RoR2 after they
            // unlocked for menus / hero select, leaving the host grab sticky
            // (relative-only, no absolute/custom cursor until restart).
            // F12 return re-arms via reactivate_primary_pointer_constraints;
            // fresh locks activate in PointerConstraintsHandler::new_constraint.
            self.sync_pointer_lock_for_surface(&surface);
        }
    }

    pub fn dispatch_pointer_button_to_pane(
        &mut self,
        pane_id: &str,
        x: f64,
        y: f64,
        button: u32,
        pressed: bool,
    ) {
        if !pressed && self.swallowed_dismiss_button == Some(button) {
            self.swallowed_dismiss_button = None;
            return;
        }
        let target = self.pointer_target_for_pane(pane_id, x, y);
        let hits_popup = target.as_ref().is_some_and(|t| t.2);
        if pressed && !hits_popup && self.has_active_grabbed_popup(pane_id) {
            self.dismiss_popups_for_pane(pane_id, true);
            self.swallowed_dismiss_button = Some(button);
            self.dispatch_pointer_motion_to_pane(pane_id, x, y);
            return;
        }
        // Skip absolute re-motion only for a locked *primary* aim path. Discord /
        // Chromium always need fresh enter coords (stale 0,0 → CSD resize / dead clicks).
        // `last_emitted_pointer_lock` is a sticky game shoe and stays true in overlay.
        let last_pf = self
            .virtual_seats
            .get(pane_id)
            .map(|v| v.last_pointer_focus.as_ref())
            .unwrap_or_else(|| self.last_pointer_focus.as_ref());
        let already_focused = target
            .as_ref()
            .is_some_and(|(s, _, _)| last_pf == Some(s));
        let is_primary = self
            .pane_registrations
            .lock()
            .iter()
            .find(|p| p.pane_id == pane_id)
            .map(|p| p.is_primary)
            .unwrap_or(false);
        let skip_motion = already_focused && self.last_emitted_pointer_lock && is_primary;
        if !skip_motion {
            self.dispatch_pointer_motion_to_pane(pane_id, x, y);
        }
        // Click acquires keyboard focus on the pane's toplevel (keep toplevel focused
        // so Chromium routes keys to its own active popup without blurring on close).
        if pressed {
            if let Some(surface) = self.toplevel_surface_for_pane(pane_id) {
                let cur_focus = self
                    .virtual_seats
                    .get(pane_id)
                    .map(|v| v.focused_surface.as_ref())
                    .unwrap_or_else(|| self.focused_surface.as_ref());
                let changed = cur_focus != Some(&surface);
                if changed {
                    self.set_focus_surface_for_pane(pane_id, Some(surface));
                }
            }
        }
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        let now_ms = self.now_ms();
        let pointer = if let Some(v) = self.virtual_seats.get(pane_id) {
            v.seat.get_pointer()
        } else {
            self.seat.get_pointer()
        };
        if let Some(pointer) = pointer {
            pointer.button(
                self,
                &smithay::input::pointer::ButtonEvent {
                    serial,
                    time: now_ms,
                    button,
                    state: if pressed {
                        smithay::backend::input::ButtonState::Pressed
                    } else {
                        smithay::backend::input::ButtonState::Released
                    },
                },
            );
            pointer.frame(self);
        }
    }

    pub fn dispatch_pointer_axis_to_pane(
        &mut self,
        pane_id: &str,
        x: f64,
        y: f64,
        horizontal: f64,
        vertical: f64,
        v120_horizontal: Option<i32>,
        v120_vertical: Option<i32>,
        wheel: bool,
    ) {
        let last_pf = self
            .virtual_seats
            .get(pane_id)
            .map(|v| v.last_pointer_focus.as_ref())
            .unwrap_or_else(|| self.last_pointer_focus.as_ref());
        let already_focused = self
            .pointer_target_for_pane(pane_id, x, y)
            .is_some_and(|(s, _, _)| last_pf == Some(&s));
        if !already_focused {
            self.dispatch_pointer_motion_to_pane(pane_id, x, y);
        }
        let now_ms = self.now_ms();
        let pointer = if let Some(v) = self.virtual_seats.get(pane_id) {
            v.seat.get_pointer()
        } else {
            self.seat.get_pointer()
        };
        if let Some(pointer) = pointer {
            let source = if wheel {
                smithay::backend::input::AxisSource::Wheel
            } else {
                smithay::backend::input::AxisSource::Continuous
            };
            let mut frame = smithay::input::pointer::AxisFrame::new(now_ms).source(source);
            if horizontal.abs() > 0.0 {
                frame = frame.value(smithay::backend::input::Axis::Horizontal, horizontal);
            }
            if vertical.abs() > 0.0 {
                frame = frame.value(smithay::backend::input::Axis::Vertical, vertical);
            }
            if let Some(v) = v120_horizontal.filter(|v| *v != 0) {
                frame = frame.v120(smithay::backend::input::Axis::Horizontal, v);
            }
            if let Some(v) = v120_vertical.filter(|v| *v != 0) {
                frame = frame.v120(smithay::backend::input::Axis::Vertical, v);
            }
            pointer.axis(self, frame);
            pointer.frame(self);
        }
    }

    pub fn dispatch_touch_down_to_pane(
        &mut self,
        pane_id: &str,
        slot: u32,
        x: f64,
        y: f64,
        time_ms: u32,
    ) {
        let target = self.pointer_target_for_pane(pane_id, x, y);
        let hits_popup = target.as_ref().is_some_and(|t| t.2);
        if !hits_popup && self.has_active_grabbed_popup(pane_id) {
            self.dismiss_popups_for_pane(pane_id, true);
            return;
        }
        let has_vseat = self.virtual_seats.contains_key(pane_id);
        if !has_vseat {
            if let Some(surface) = self.toplevel_surface_for_pane(pane_id) {
                if self.focused_surface.as_ref() != Some(&surface) {
                    self.set_focus_surface(Some(surface));
                }
            }
        }
        if let Some((surface, surface_origin, _)) = target {
            self.active_touch_slots.insert(slot, pane_id.to_string());
            let touch = if let Some(v) = self.virtual_seats.get(pane_id) {
                self.dirty_virtual_touch_panes.insert(pane_id.to_string());
                v.seat.get_touch()
            } else {
                self.seat.get_touch()
            };
            if let Some(touch) = touch {
                let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                let time = if time_ms > 0 { time_ms } else { self.now_ms() };
                touch.down(
                    self,
                    Some((surface, surface_origin)),
                    &smithay::input::touch::DownEvent {
                        slot: smithay::backend::input::TouchSlot::from(Some(slot)),
                        location: Point::from((x, y)),
                        serial,
                        time,
                    },
                );
            }
        }
    }

    pub fn dispatch_touch_motion_to_pane(
        &mut self,
        pane_id: &str,
        slot: u32,
        x: f64,
        y: f64,
        time_ms: u32,
    ) {
        let focus = self
            .pointer_target_for_pane(pane_id, x, y)
            .map(|(s, o, _)| (s, o));
        let touch = if let Some(v) = self.virtual_seats.get(pane_id) {
            self.dirty_virtual_touch_panes.insert(pane_id.to_string());
            v.seat.get_touch()
        } else {
            self.seat.get_touch()
        };
        if let Some(touch) = touch {
            let time = if time_ms > 0 { time_ms } else { self.now_ms() };
            touch.motion(
                self,
                focus,
                &smithay::input::touch::MotionEvent {
                    slot: smithay::backend::input::TouchSlot::from(Some(slot)),
                    location: Point::from((x, y)),
                    time,
                },
            );
        }
    }

    pub fn dispatch_touch_up(&mut self, slot: u32, time_ms: u32) {
        let pane_id = self.active_touch_slots.remove(&slot);
        let touch = if let Some(ref pid) = pane_id {
            if let Some(v) = self.virtual_seats.get(pid) {
                self.dirty_virtual_touch_panes.insert(pid.clone());
                v.seat.get_touch()
            } else {
                self.seat.get_touch()
            }
        } else {
            self.seat.get_touch()
        };
        if let Some(touch) = touch {
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            let time = if time_ms > 0 { time_ms } else { self.now_ms() };
            touch.up(
                self,
                &smithay::input::touch::UpEvent {
                    slot: smithay::backend::input::TouchSlot::from(Some(slot)),
                    serial,
                    time,
                },
            );
        }
    }

    pub fn dispatch_touch_frame(&mut self) {
        let vpanes: Vec<String> = self.dirty_virtual_touch_panes.drain().collect();
        for pid in vpanes {
            if let Some(touch) = self.virtual_seats.get(&pid).and_then(|v| v.seat.get_touch()) {
                touch.frame(self);
            }
        }
        if let Some(touch) = self.seat.get_touch() {
            touch.frame(self);
        }
    }

    pub fn dispatch_touch_cancel(&mut self) {
        self.active_touch_slots.clear();
        self.dirty_virtual_touch_panes.clear();
        let v_touches: Vec<_> = self
            .virtual_seats
            .values()
            .filter_map(|v| v.seat.get_touch())
            .collect();
        for touch in v_touches {
            touch.cancel(self);
        }
        if let Some(touch) = self.seat.get_touch() {
            touch.cancel(self);
        }
    }

    pub fn dispatch_keyboard_to_pane(&mut self, pane_id: &str, keycode: u32, pressed: bool) {
        let Some(surface) = self.toplevel_surface_for_pane(pane_id) else {
            return;
        };
        let (focus_changed, keyboard) = if let Some(v) = self.virtual_seats.get_mut(pane_id) {
            let changed = v.focused_surface.as_ref().map(|s| s != &surface).unwrap_or(true);
            v.focused_surface = Some(surface.clone());
            (changed, v.seat.get_keyboard())
        } else {
            let changed = self
                .focused_surface
                .as_ref()
                .map(|s| s != &surface)
                .unwrap_or(true);
            self.focused_surface = Some(surface.clone());
            (changed, self.seat.get_keyboard())
        };
        let now_ms = self.now_ms();
        if let Some(keyboard) = keyboard {
            // Only (re)enter when the focused surface changes — per-key set_focus
            // churns enter/leave for Electron and feels like delayed/duped typing.
            if focus_changed {
                let focus_serial = smithay::utils::SERIAL_COUNTER.next_serial();
                keyboard.set_focus(self, Some(surface), focus_serial);
            }
            let key_serial = smithay::utils::SERIAL_COUNTER.next_serial();
            let xkb_keycode = smithay::input::keyboard::Keycode::new(keycode);
            let key_state = if pressed {
                smithay::backend::input::KeyState::Pressed
            } else {
                smithay::backend::input::KeyState::Released
            };
            keyboard.input(
                self,
                xkb_keycode,
                key_state,
                key_serial,
                now_ms,
                |_, _, _| smithay::input::keyboard::FilterResult::<()>::Forward,
            );
        }
    }

    /// Host text-input-v3 commit. The nested client only has `wl_keyboard`, so
    /// each character is a press/release of the keymap key that produces it.
    pub fn dispatch_text_to_pane(&mut self, pane_id: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(surface) = self.toplevel_surface_for_pane(pane_id) else {
            return;
        };
        let (focus_changed, keyboard_opt) = if let Some(v) = self.virtual_seats.get_mut(pane_id) {
            let changed = v.focused_surface.as_ref().map(|s| s != &surface).unwrap_or(true);
            v.focused_surface = Some(surface.clone());
            (changed, v.seat.get_keyboard())
        } else {
            let changed = self
                .focused_surface
                .as_ref()
                .map(|s| s != &surface)
                .unwrap_or(true);
            self.focused_surface = Some(surface.clone());
            (changed, self.seat.get_keyboard())
        };
        let Some(mut keyboard) = keyboard_opt else {
            return;
        };
        if focus_changed {
            let focus_serial = smithay::utils::SERIAL_COUNTER.next_serial();
            keyboard.set_focus(self, Some(surface), focus_serial);
        }
        let strokes = keyboard.with_xkb_state(self, |ctx| {
            let xkb = ctx.xkb().lock().unwrap();
            let layout = xkb.active_layout().0;
            // Keymap stays borrowed only for this lookup. `input` locks the same state.
            let keymap = unsafe { xkb.keymap() };
            let mut out = Vec::with_capacity(text.chars().count());
            for ch in text.chars() {
                out.push(keymap_stroke(keymap, layout, ch));
            }
            out
        });
        let now_ms = self.now_ms();
        for stroke in strokes.into_iter().flatten() {
            self.tap_keymap_stroke(&keyboard, stroke, now_ms);
        }
    }

    fn tap_keymap_stroke(
        &mut self,
        keyboard: &smithay::input::keyboard::KeyboardHandle<Self>,
        stroke: KeymapStroke,
        now_ms: u32,
    ) {
        use smithay::backend::input::KeyState;
        use smithay::input::keyboard::{FilterResult, Keycode};
        // evdev+8. Level 1 is Shift, level 2 is AltGr on a standard layout.
        const SHIFT: u32 = 42 + 8;
        const ALTGR: u32 = 100 + 8;
        let mut mods = [0u32; 2];
        let mut n = 0usize;
        if stroke.level >= 1 && stroke.keycode != SHIFT {
            mods[n] = SHIFT;
            n += 1;
        }
        if stroke.level >= 2 && stroke.keycode != ALTGR {
            mods[n] = ALTGR;
            n += 1;
        }
        let tap = |this: &mut Self, keycode: u32, pressed: bool| {
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            let state = if pressed { KeyState::Pressed } else { KeyState::Released };
            keyboard.input(this, Keycode::new(keycode), state, serial, now_ms, |_, _, _| {
                FilterResult::<()>::Forward
            });
        };
        for i in 0..n {
            tap(self, mods[i], true);
        }
        tap(self, stroke.keycode, true);
        tap(self, stroke.keycode, false);
        for i in (0..n).rev() {
            tap(self, mods[i], false);
        }
    }
}

struct KeymapStroke {
    keycode: u32,
    level: u32,
}

fn keymap_stroke(
    keymap: &smithay::input::keyboard::xkb::Keymap,
    layout: u32,
    ch: char,
) -> Option<KeymapStroke> {
    use smithay::input::keyboard::xkb::{self, Keycode, Keysym};
    let want = match ch {
        '\n' | '\r' => Keysym::new(0xff0d),
        '\t' => Keysym::new(0xff09),
        '\u{8}' | '\u{7f}' => Keysym::new(0xff08),
        _ => xkb::utf32_to_keysym(ch as u32),
    };
    if want.raw() == 0 {
        return None;
    }
    let min = keymap.min_keycode().raw();
    let max = keymap.max_keycode().raw();
    for code in min..=max {
        let key = Keycode::new(code);
        let levels = keymap.num_levels_for_key(key, layout).min(3);
        for level in 0..levels {
            if keymap
                .key_get_syms_by_level(key, layout, level)
                .iter()
                .any(|sym| *sym == want)
            {
                return Some(KeymapStroke {
                    keycode: code,
                    level,
                });
            }
        }
    }
    debug!("[lotus-nest] text-input char U+{:04X} has no keymap key", ch as u32);
    None
}

// 1. Compositor protocol handler
impl CompositorHandler for LotusWaylandState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(state) = client.get_data::<ClientState>() {
            &state.compositor_state
        } else if let Some(state) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            &state.compositor_state
        } else {
            panic!("Unknown client state type connected to sub-compositor");
        }
    }

    fn commit(&mut self, surface: &WlSurface) {
        let surface_id = unique_surface_id(surface);
        self.known_surfaces.insert(surface_id, surface.clone());

        // Track buffer state the way smithay desktop helpers expect. Harmless for our
        // own import path; required for correct Xwayland buffer lifecycle.
        on_commit_buffer_handler::<Self>(surface);

        // Check surface role: cursor surfaces must NEVER be assigned to any pane,
        // nor should their buffer updates be treated as application window frames.
        let role = smithay::wayland::compositor::get_role(surface);
        let is_cursor = role == Some(CURSOR_IMAGE_ROLE);
        let is_popup = self.popup_records.contains_key(&surface_id) || role == Some("xdg_popup");
        let is_subsurface = !is_cursor
            && !is_popup
            && (role == Some(SUBSURFACE_ROLE)
                || self.subsurface_records.contains_key(&surface_id)
                || get_parent(surface).is_some());

        // Cursor bitmap updates — Wine/Xwayland often hides via NULL/transparent buffer
        // commit and restores by attaching a real buffer + commit *without* set_cursor.
        let is_active_cursor = is_cursor
            || self
                .current_cursor_surface
                .as_ref()
                .is_some_and(|s| s == surface);
        // GTK commits the cursor wl_surface before wl_pointer.set_cursor assigns
        // CURSOR_IMAGE_ROLE. That commit has no role and a pointer-sized SHM
        // buffer. Importing it as the pane frame stretches the cursor image to
        // the window for 1–2 frames — the screen-tall flash when the pointer
        // enters Ghostty off a resize grip.
        if !is_active_cursor && !is_popup && !is_subsurface && Self::is_unroled_pointer_buffer(surface) {
            Self::take_frame_callbacks(surface, &self.surface_to_pane, &self.pending_frame_callbacks);
            return;
        }

        if is_active_cursor {
            Self::take_frame_callbacks(surface, &self.surface_to_pane, &self.pending_frame_callbacks);
            self.current_cursor_surface = Some(surface.clone());
            match Self::cursor_from_surface(surface) {
                Some(cursor) => self.emit_cursor(cursor),
                // NULL / empty / fully-transparent buffer → hidden (OW load→hero-select).
                None => self.emit_cursor(NestedCursor::Hidden),
            }
            // Lock may have been destroyed without a motion — re-sync shoes.
            if let Some(focus) = self.last_pointer_focus.clone() {
                self.sync_pointer_lock_for_surface(&focus);
            }
            return;
        }

        if is_popup {
            let popup_buf_dims = Self::surface_buffer_dims(surface);

            if popup_buf_dims.is_none() {
                Self::take_frame_callbacks(surface, &self.surface_to_pane, &self.pending_frame_callbacks);
                let pane_id = self.popup_records.get_mut(&surface_id).map(|rec| {
                    rec.mapped = false;
                    rec.pane_id.clone()
                });
                self.clear_pointer_focus_if_matches(surface_id);
                if let Some(pane_id) = pane_id {
                    let _ = self.event_sender.send(WaylandEvent::PopupUnmapped {
                        pane_id: pane_id.clone(),
                        surface_id,
                    });
                    self.request_pane_redraw(&pane_id);
                }
                return;
            }

            let (bw, bh) = popup_buf_dims.unwrap();
            let (gx, gy) = Self::window_geometry_offset(surface);
            let mut dismissed_popup = false;
            let mut config_update: Option<(String, i32, i32, u32, u32)> = None;
            if let Some(rec) = self.popup_records.get_mut(&surface_id) {
                if rec.dismissed {
                    dismissed_popup = true;
                } else {
                    let prev_origin = rec.render_origin();
                    let prev_dims = (rec.buf_w, rec.buf_h);
                    let was_mapped = rec.mapped;
                    rec.geo_offset_x = gx;
                    rec.geo_offset_y = gy;
                    rec.buf_w = bw;
                    rec.buf_h = bh;
                    rec.mapped = true;
                    let new_origin = rec.render_origin();
                    if !was_mapped || prev_origin != new_origin || prev_dims != (bw, bh) {
                        config_update = Some((
                            rec.pane_id.clone(),
                            new_origin.0,
                            new_origin.1,
                            bw,
                            bh,
                        ));
                    }
                }
            }
            if dismissed_popup {
                Self::take_frame_callbacks(surface, &self.surface_to_pane, &self.pending_frame_callbacks);
                return;
            }
            if let Some((pane_id, rx, ry, width, height)) = config_update {
                let _ = self.event_sender.send(WaylandEvent::PopupConfigured {
                    pane_id,
                    surface_id,
                    x: rx,
                    y: ry,
                    width,
                    height,
                });
            }
        }

        if is_subsurface {
            let sub_buf_dims = Self::surface_buffer_dims(surface);
            if sub_buf_dims.is_none() {
                Self::take_frame_callbacks(surface, &self.surface_to_pane, &self.pending_frame_callbacks);
                let pane_id = self.subsurface_records.get_mut(&surface_id).map(|rec| {
                    rec.mapped = false;
                    rec.pane_id.clone()
                });
                self.clear_pointer_focus_if_matches(surface_id);
                if let Some(pane_id) = pane_id {
                    let _ = self.event_sender.send(WaylandEvent::PopupUnmapped {
                        pane_id: pane_id.clone(),
                        surface_id,
                    });
                    self.request_pane_redraw(&pane_id);
                }
                return;
            }
            if let (Some((bw, bh)), Some((sx, sy, pane_id))) =
                (sub_buf_dims, self.subsurface_offset_and_pane(surface))
            {
                let changed = self
                    .subsurface_records
                    .get(&surface_id)
                    .map(|prev| {
                        !prev.mapped
                            || (prev.x, prev.y, prev.width, prev.height) != (sx, sy, bw, bh)
                    })
                    .unwrap_or(true);
                self.subsurface_records.insert(
                    surface_id,
                    SubsurfaceRecord {
                        surface: surface.clone(),
                        pane_id: pane_id.clone(),
                        x: sx,
                        y: sy,
                        width: bw,
                        height: bh,
                        mapped: true,
                    },
                );
                if !self.subsurface_order.contains(&surface_id) {
                    self.subsurface_order.push(surface_id);
                }
                self.surface_to_pane.lock().insert(surface_id, pane_id.clone());
                if changed {
                    let _ = self.event_sender.send(WaylandEvent::PopupConfigured {
                        pane_id,
                        surface_id,
                        x: sx,
                        y: sy,
                        width: bw,
                        height: bh,
                    });
                }
            }
        } else if !is_cursor && !self.subsurface_records.is_empty() {
            // Double-buffered wl_subsurface.set_position takes effect on parent commit.
            let updates: Vec<(u32, i32, i32, u32, u32, String)> = self
                .subsurface_order
                .iter()
                .filter_map(|&sid| {
                    let rec = self.subsurface_records.get(&sid)?;
                    if !rec.mapped {
                        return None;
                    }
                    let (sx, sy, pane_id) = self.subsurface_offset_and_pane(&rec.surface)?;
                    if (sx, sy) != (rec.x, rec.y) || pane_id != rec.pane_id {
                        Some((sid, sx, sy, rec.width, rec.height, pane_id))
                    } else {
                        None
                    }
                })
                .collect();
            for (sid, sx, sy, w, h, pane_id) in updates {
                if let Some(rec) = self.subsurface_records.get_mut(&sid) {
                    rec.x = sx;
                    rec.y = sy;
                    rec.pane_id = pane_id.clone();
                }
                let _ = self.event_sender.send(WaylandEvent::PopupConfigured {
                    pane_id,
                    surface_id: sid,
                    x: sx,
                    y: sy,
                    width: w,
                    height: h,
                });
            }
        }

        // Dynamic surface-to-pane mapping if not yet registered and not a cursor/popup/subsurface
        if !is_cursor && !is_popup && !is_subsurface {
            let mut s2p = self.surface_to_pane.lock();
            if !s2p.contains_key(&surface_id) {
                // Check if surface is a subsurface of an existing parent
                let parent_pane = smithay::wayland::compositor::get_parent(surface)
                    .and_then(|p| s2p.get(&unique_surface_id(&p)).cloned());

                // Or check connection client tag
                let client_pane = surface.client().and_then(|c| {
                    c.get_data::<ClientState>().and_then(|cs| cs.pane_id.clone())
                });

                // Tagged clients (Discord's dedicated socket) stay on their pane.
                // Untagged (Xwayland) always go to primary — never steal Discord's slot.
                let pane_id_to_assign = parent_pane.or(client_pane);

                let mut panes = self.pane_registrations.lock();
                let matched_pos = if let Some(ref target_id) = pane_id_to_assign {
                    panes.iter().position(|p| &p.pane_id == target_id)
                } else {
                    panes.iter().position(|p| p.is_primary)
                };
                if let Some(pos) = matched_pos {
                    let pane = &mut panes[pos];
                    let is_transient = self.splash_or_override_surfaces.lock().contains(&surface_id)
                        || self
                            .x11_surfaces
                            .get(&surface_id)
                            .is_some_and(Self::is_splash_or_override_redirect);
                    if !is_transient {
                        if pane.surface_id.load(Ordering::SeqCst) == u32::MAX {
                            pane.surface_id.store(surface_id, Ordering::SeqCst);
                        }
                        // Don't flip active on every untagged commit — Steam helpers would win.
                        // Size-based promotion happens in pump_frames; only seed if empty.
                        if pane.active_surface_id.load(Ordering::SeqCst) == u32::MAX {
                            pane.active_surface_id.store(surface_id, Ordering::SeqCst);
                        }
                    }
                    s2p.insert(surface_id, pane.pane_id.clone());
                    debug!("[lotus-nest] dynamically assigned committed surface {} to pane '{}' (transient={})", surface_id, pane.pane_id, is_transient);
                }
            }
        }

        if !is_cursor && !is_popup && !is_subsurface {
            let pane_for_focus = self.surface_to_pane.lock().get(&surface_id).cloned();
            if let Some(ref pid) = pane_for_focus {
                if let Some(vseat) = self.virtual_seats.get(pid) {
                    if vseat.focused_surface.is_none() {
                        self.set_focus_surface_for_pane(pid, Some(surface.clone()));
                    }
                } else if self.focused_surface.is_none()
                    && (self.host_game_mode || !self.surface_is_primary(surface))
                {
                    self.set_focus_surface(Some(surface.clone()));
                }
            } else if self.focused_surface.is_none()
                && (self.host_game_mode || !self.surface_is_primary(surface))
            {
                self.set_focus_surface(Some(surface.clone()));
            }
        }

        if !is_cursor && !is_popup && !is_subsurface {
            let win_geom = Self::window_geometry_rect(surface);
            if self.last_surface_geometry.get(&surface_id).copied().flatten() != win_geom
                || !self.last_surface_geometry.contains_key(&surface_id)
            {
                self.last_surface_geometry.insert(surface_id, win_geom);
                let _ = self.event_sender.send(WaylandEvent::SurfaceGeometry {
                    surface_id,
                    geometry: win_geom,
                });
            }
            if let Some(top) = self.toplevel_surfaces.get(&surface_id).cloned() {
                let pane_id = self.surface_to_pane.lock().get(&surface_id).cloned();
                if let Some(pane_id) = pane_id {
                    if let Some((dock_size, false, true)) = self.pane_dock_info(&pane_id) {
                        let declared_min = Self::toplevel_declared_min_size(surface);
                        let want = aspect_matched_configure_size(dock_size, declared_min);
                        if self.last_toplevel_configure.get(&surface_id) != Some(&want) {
                            self.last_toplevel_configure.insert(surface_id, want);
                            top.with_pending_state(|s| {
                                s.size = Some((want.0 as i32, want.1 as i32).into());
                                s.states.set(xdg_toplevel::State::TiledLeft);
                                s.states.set(xdg_toplevel::State::TiledRight);
                                s.states.set(xdg_toplevel::State::TiledTop);
                                s.states.set(xdg_toplevel::State::TiledBottom);
                            });
                            top.send_configure();
                            info!(
                                "[lotus-nest] aspect-matched toplevel {} on pane '{}' to {}x{} (dock {}x{}, min {}x{})",
                                surface_id,
                                pane_id,
                                want.0,
                                want.1,
                                dock_size.0,
                                dock_size.1,
                                declared_min.0,
                                declared_min.1
                            );
                        }
                    }
                }
            }
        }

        let commit_pane_id = self.surface_to_pane.lock().get(&surface_id).cloned();
        let mut new_presentation_feedbacks = Vec::new();
        with_states(surface, |states| {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let current = attrs.current();

            // Collect any pending frame callbacks requested by the client
            if !current.frame_callbacks.is_empty() {
                let mut map = self.pending_frame_callbacks.lock().unwrap();
                map.entry(commit_pane_id.clone())
                    .or_default()
                    .extend(std::mem::take(&mut current.frame_callbacks));
            }

            // Drain wp_presentation_feedback — presented only after host eglSwapBuffers.
            let mut feedback_state = states
                .cached_state
                .get::<PresentationFeedbackCachedState>();
            let callbacks = std::mem::take(&mut feedback_state.current().callbacks);
            if !callbacks.is_empty() {
                new_presentation_feedbacks = callbacks;
            }
        });
        let staged_feedback = !new_presentation_feedbacks.is_empty();
        if staged_feedback {
            self.presentation_handoff
                .stage(surface_id, new_presentation_feedbacks);
        }

        // IMPORTANT: `on_commit_buffer_handler` above *takes* BufferAssignment::NewBuffer
        // out of SurfaceAttributes. Reading attrs.buffer afterwards always looks like
        // "no buffer change" — which is why Discord/game panes went blank. Pull the
        // live buffer from RendererSurfaceState instead (works for first attach AND
        // later damage-only commits that keep the same wl_buffer).
        if !is_cursor {
            let imported = with_renderer_surface_state(surface, |state| {
                let held = state.buffer().cloned();
                let Some(wl_buf) = state.buffer() else {
                    return (false, false);
                };
                match smithay::wayland::dmabuf::get_dmabuf(wl_buf) {
                    Ok(dmabuf) => {
                        {
                            use std::sync::atomic::{AtomicU64, Ordering};
                            static DMA_COMMITS: AtomicU64 = AtomicU64::new(0);
                            let n = DMA_COMMITS.fetch_add(1, Ordering::Relaxed) + 1;
                            if n <= 12 || n % 240 == 0 {
                                info!(
                                    "[lotus-nest] surface {} committed DMA-BUF #{} ({}x{})",
                                    surface_id,
                                    n,
                                    dmabuf.width(),
                                    dmabuf.height()
                                );
                            }
                        }
                        let (commit_seq, fresh) = match held.clone() {
                            Some(buf) => self.track_dma_buffer(surface_id, buf),
                            None => (0, true),
                        };
                        let waiting_fence = if fresh {
                            let mut desc = DmabufFrameDescriptor::new(surface_id, dmabuf.clone());
                            desc.commit_seq = commit_seq;
                            self.arm_acquire_fence(desc)
                        } else {
                            false
                        };
                        if waiting_fence {
                            self.acquire_wait = true;
                        }
                        // fd cache only. Locked vsync pins the wl_buffer in
                        // `buffer_holds` until a newer frame is presented, so
                        // dropping an older Dmabuf clone cannot recycle the
                        // image still being scanned out.
                        let old = self.active_dmabuf.replace(dmabuf.clone());
                        self.previous_dmabuf = old;
                        (!waiting_fence, !fresh)
                    }
                    Err(dma_err) => {
                        let shm_res = smithay::wayland::shm::with_buffer_contents(
                            wl_buf,
                            |ptr, _len, data| {
                                let slice = unsafe {
                                    std::slice::from_raw_parts(
                                        ptr.offset(data.offset as isize),
                                        (data.stride * data.height) as usize,
                                    )
                                };
                                let mut bytes = slice.to_vec();
                                if data.format
                                    == wayland_server::protocol::wl_shm::Format::Xrgb8888
                                {
                                    let stride_usize = data.stride.max(0) as usize;
                                    let w_usize = data.width.max(0) as usize;
                                    let h_usize = data.height.max(0) as usize;
                                    for row in 0..h_usize {
                                        let row_start = row * stride_usize;
                                        for col in 0..w_usize {
                                            let a_idx = row_start + col * 4 + 3;
                                            if a_idx < bytes.len() {
                                                bytes[a_idx] = 255;
                                            }
                                        }
                                    }
                                }
                                (
                                    data.width as u32,
                                    data.height as u32,
                                    data.stride as u32,
                                    bytes,
                                )
                            },
                        );
                        match shm_res {
                            Ok((width, height, stride, bytes)) => {
                                log::trace!(
                                    "[lotus-nest] surface {} committed SHM buffer ({}x{})",
                                    surface_id, width, height
                                );
                                let commit_seq = match held {
                                    Some(buf) => self.track_shm_buffer(surface_id, buf),
                                    None => 0,
                                };
                                let _ = self.event_sender.send(WaylandEvent::ShmFrameCommitted {
                                    surface_id,
                                    commit_seq,
                                    width,
                                    height,
                                    stride,
                                    data: bytes,
                                });
                                (true, false)
                            }
                            Err(shm_err) => {
                                warn!(
                                    "[lotus-nest] surface {} buffer could not be imported as DMA-BUF ({:?}) nor SHM ({:?})",
                                    surface_id, dma_err, shm_err
                                );
                                (false, false)
                            }
                        }
                    }
                }
            });
            let (wake_import, deduped) = imported.unwrap_or((false, false));
            let held_for_fence = self.acquire_wait;
            self.acquire_wait = false;
            if self.vsync_fifo() && staged_feedback && !held_for_fence && (deduped || !wake_import)
            {
                self.presentation_handoff.discard_newest(surface_id);
            }
            if wake_import {
                // Game-driven present: primary commit wakes host for composite+swap.
                // Overlay commits piggyback (no independent swap) while the game is live.
                // FrameDone / wp_presentation fire only AFTER that swap (not here).
                // A frame still waiting on its acquire fence wakes from that fd instead.
                self.wake_for_committed_frame(surface_id);
            }
        }
        // Intentionally do NOT send_frame_callbacks here. Host acks FrameDone only
        // after a real swap so clients (Xwayland/Discord) pace to vsync / VRR.
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        let surface_id = unique_surface_id(surface);
        if self.popup_records.contains_key(&surface_id) {
            self.cleanup_popup(surface_id);
            return;
        }
        self.subsurface_order.retain(|&id| id != surface_id);
        if let Some(rec) = self.subsurface_records.remove(&surface_id) {
            self.known_surfaces.remove(&surface_id);
            self.surface_to_pane.lock().remove(&surface_id);
            self.buffer_holds.remove(&surface_id);
            self.last_surface_geometry.remove(&surface_id);
            self.clear_pointer_focus_if_matches(surface_id);
            let _ = self.event_sender.send(WaylandEvent::PopupDestroyed {
                pane_id: rec.pane_id.clone(),
                surface_id,
            });
            self.request_pane_redraw(&rec.pane_id);
            return;
        }
        self.known_surfaces.remove(&surface_id);
        self.surface_to_pane.lock().remove(&surface_id);
        self.buffer_holds.remove(&surface_id);
        self.last_toplevel_configure.remove(&surface_id);
        self.clear_pointer_focus_if_matches(surface_id);
        if self
            .focused_surface
            .as_ref()
            .is_some_and(|s| unique_surface_id(s) == surface_id)
        {
            self.focused_surface = None;
        }
    }
}
delegate_compositor!(LotusWaylandState);

// 2. Output and Viewporter protocol handlers
impl OutputHandler for LotusWaylandState {}
delegate_output!(LotusWaylandState);
delegate_viewporter!(LotusWaylandState);

// 3. XDG Shell protocol handler
impl XdgShellHandler for LotusWaylandState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let surface_id = unique_surface_id(surface.wl_surface());
        self.known_surfaces.insert(surface_id, surface.wl_surface().clone());
        self.toplevel_surfaces.insert(surface_id, surface.clone());

        // 1. Determine owning pane:
        // First priority: dedicated connection pane tag (ClientState.pane_id)
        // Second priority: explicit match_app_id
        let client_pane_id = surface.wl_surface().client().and_then(|c| {
            c.get_data::<ClientState>().and_then(|cs| cs.pane_id.clone())
        });
        let (_init_title, init_app_id) = get_toplevel_title_and_app_id(&surface);

        let mut assigned_size = self.target_size;
        let mut owning_pane_id: Option<String> = None;
        let mut prev_toplevel_to_deactivate: Option<ToplevelSurface> = None;

        {
            let mut panes = self.pane_registrations.lock();
            let mut s2p = self.surface_to_pane.lock();

            let matched_pos = if let Some(ref target_pid) = client_pane_id {
                panes.iter().position(|p| &p.pane_id == target_pid)
            } else if !init_app_id.is_empty() {
                panes
                    .iter()
                    .position(|p| {
                        p.match_app_id
                            .as_deref()
                            .is_some_and(|m| m.eq_ignore_ascii_case(&init_app_id))
                    })
                    .or_else(|| panes.iter().position(|p| p.is_primary))
            } else {
                panes.iter().position(|p| p.is_primary)
            };

            if let Some(pos) = matched_pos {
                let pane = &mut panes[pos];
                let p_id = pane.pane_id.clone();
                owning_pane_id = Some(p_id.clone());
                pane.surface_id.store(surface_id, Ordering::SeqCst);
                pane.active_surface_id.store(surface_id, Ordering::SeqCst);
                s2p.insert(surface_id, p_id.clone());
                assigned_size = pane.target_size;

                // Deactivate previous top of stack if any
                let stack = self.pane_toplevel_stacks.entry(p_id.clone()).or_default();
                if let Some(&prev_id) = stack.last() {
                    if let Some(prev) = self.toplevel_surfaces.get(&prev_id) {
                        prev_toplevel_to_deactivate = Some(prev.clone());
                    }
                }
                stack.push(surface_id);

                debug!("[lotus-nest] assigned Wayland toplevel surface {} to pane '{}' (target size: {}x{})", surface_id, p_id, assigned_size.0, assigned_size.1);
            } else {
                debug!("[lotus-nest] new XDG toplevel surface {} registered (fallback {}x{})", surface_id, assigned_size.0, assigned_size.1);
            }
        }

        if let Some(prev) = prev_toplevel_to_deactivate {
            prev.with_pending_state(|s| {
                s.states.unset(xdg_toplevel::State::Activated);
            });
            prev.send_configure();
        }

        // Activated: primary always; overlay only when host is NOT in game mode.
        // Otherwise Discord thinks it is focused and suppresses desktop Notify.
        let is_primary_owner = owning_pane_id.as_ref().and_then(|pid| {
            self.pane_registrations
                .lock()
                .iter()
                .find(|p| &p.pane_id == pid)
                .map(|p| p.is_primary)
        });
        let grant_activated = match is_primary_owner {
            Some(true) => true,
            Some(false) => {
                !self.host_game_mode
                    || owning_pane_id
                        .as_deref()
                        .is_some_and(|pid| self.virtual_seats.contains_key(pid))
            }
            None => !self.host_game_mode,
        };
        let configure_size = owning_pane_id
            .as_deref()
            .map(|pid| {
                self.configure_size_for_toplevel(
                    pid,
                    surface.wl_surface(),
                    assigned_size,
                )
            })
            .unwrap_or(assigned_size);
        self.last_toplevel_configure
            .insert(surface_id, configure_size);
        surface.with_pending_state(|state| {
            Self::set_docked_toplevel_states(state, configure_size, grant_activated);
        });
        surface.send_configure();
        if let Some(ref pid) = owning_pane_id {
            if let Some(p) = self
                .pane_registrations
                .lock()
                .iter()
                .find(|p| &p.pane_id == pid)
            {
                *p.last_configured_size.lock() = assigned_size;
            }
        }

        if grant_activated {
            if let Some(ref pid) = owning_pane_id {
                self.set_focus_surface_for_pane(pid, Some(surface.wl_surface().clone()));
            } else {
                self.set_focus_surface(Some(surface.wl_surface().clone()));
            }
        }
        self.toplevels.push(surface.clone());
        self.toplevel = Some(surface.clone());

        if let Some(p_id) = owning_pane_id {
            let (title, app_id) = get_toplevel_title_and_app_id(&surface);
            let _ = self.event_sender.send(WaylandEvent::WindowCreated {
                pane_id: p_id,
                surface_id,
                title,
                app_id,
                role: "toplevel".into(),
                width: assigned_size.0,
                height: assigned_size.1,
            });
        }
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let surface_id = unique_surface_id(surface.wl_surface());
        self.known_surfaces.remove(&surface_id);
        self.toplevel_surfaces.remove(&surface_id);
        self.last_toplevel_configure.remove(&surface_id);
        self.toplevels.retain(|t| unique_surface_id(t.wl_surface()) != surface_id);

        let mut pane_to_notify: Option<(String, u32)> = None;
        let mut new_active_top: Option<ToplevelSurface> = None;

        for (pane_id, stack) in self.pane_toplevel_stacks.iter_mut() {
            if let Some(pos) = stack.iter().position(|&id| id == surface_id) {
                stack.remove(pos);
                debug!("[lotus-nest] toplevel surface {} destroyed on pane '{}'", surface_id, pane_id);
                if let Some(&top_id) = stack.last() {
                    pane_to_notify = Some((pane_id.clone(), top_id));
                    if let Some(top) = self.toplevel_surfaces.get(&top_id) {
                        new_active_top = Some(top.clone());
                    }
                }
                let _ = self.event_sender.send(WaylandEvent::WindowClosed {
                    pane_id: pane_id.clone(),
                    surface_id,
                });
                break;
            }
        }
        let child_popups: Vec<u32> = self
            .popup_records
            .iter()
            .filter(|(_, rec)| rec.parent_id == surface_id)
            .map(|(&id, _)| id)
            .collect();
        for pid in child_popups {
            if let Some(rec) = self.popup_records.get(&pid) {
                if rec.surface.alive() {
                    rec.surface.send_popup_done();
                }
            }
            self.cleanup_popup(pid);
        }

        if let Some((pane_id, next_id)) = pane_to_notify {
            {
                let panes = self.pane_registrations.lock();
                if let Some(p) = panes.iter().find(|p| p.pane_id == pane_id) {
                    p.active_surface_id.store(next_id, Ordering::SeqCst);
                    p.surface_id.store(next_id, Ordering::SeqCst);
                }
            }
            if let Some(top) = new_active_top {
                let pane_is_primary = {
                    let panes = self.pane_registrations.lock();
                    panes
                        .iter()
                        .find(|p| p.pane_id == pane_id)
                        .map(|p| p.is_primary)
                        .unwrap_or(false)
                };
                let grant = pane_is_primary || !self.host_game_mode;
                top.with_pending_state(|s| {
                    if grant {
                        s.states.set(xdg_toplevel::State::Activated);
                    } else {
                        s.states.unset(xdg_toplevel::State::Activated);
                    }
                });
                top.send_configure();
                if grant {
                    self.set_focus_surface(Some(top.wl_surface().clone()));
                }
            }
        }
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        let surface_id = unique_surface_id(surface.wl_surface());
        let (title, app_id) = get_toplevel_title_and_app_id(&surface);
        let s2p = self.surface_to_pane.lock();
        if let Some(pane_id) = s2p.get(&surface_id) {
            let _ = self.event_sender.send(WaylandEvent::WindowUpdated {
                pane_id: pane_id.clone(),
                surface_id,
                title,
                app_id,
                width: 0,
                height: 0,
            });
        }
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        let surface_id = unique_surface_id(surface.wl_surface());
        let (_title, app_id) = get_toplevel_title_and_app_id(&surface);
        if !app_id.is_empty() {
            let client_pane_id = surface.wl_surface().client().and_then(|c| {
                c.get_data::<ClientState>().and_then(|cs| cs.pane_id.clone())
            });
            if client_pane_id.is_none() {
                let target_pane = {
                    let panes = self.pane_registrations.lock();
                    panes.iter().find_map(|p| {
                        p.match_app_id
                            .as_deref()
                            .filter(|m| m.eq_ignore_ascii_case(&app_id))
                            .map(|_| (p.pane_id.clone(), p.target_size))
                    })
                };
                if let Some((target_pid, target_size)) = target_pane {
                    let prev_pid = self.surface_to_pane.lock().get(&surface_id).cloned();
                    if prev_pid.as_deref() != Some(target_pid.as_str()) {
                        if let Some(ref old_pid) = prev_pid {
                            if let Some(stack) = self.pane_toplevel_stacks.get_mut(old_pid) {
                                stack.retain(|&id| id != surface_id);
                            }
                        }
                        {
                            let mut panes = self.pane_registrations.lock();
                            if let Some(old_pid) = prev_pid.as_deref() {
                                if let Some(old_pane) = panes.iter_mut().find(|p| p.pane_id == old_pid) {
                                    if old_pane.surface_id.load(Ordering::SeqCst) == surface_id {
                                        old_pane.surface_id.store(u32::MAX, Ordering::SeqCst);
                                    }
                                    if old_pane.active_surface_id.load(Ordering::SeqCst) == surface_id {
                                        old_pane.active_surface_id.store(u32::MAX, Ordering::SeqCst);
                                    }
                                }
                            }
                            if let Some(new_pane) = panes.iter_mut().find(|p| p.pane_id == target_pid) {
                                new_pane.surface_id.store(surface_id, Ordering::SeqCst);
                                new_pane.active_surface_id.store(surface_id, Ordering::SeqCst);
                            }
                        }
                        self.surface_to_pane.lock().insert(surface_id, target_pid.clone());
                        self.pane_toplevel_stacks.entry(target_pid.clone()).or_default().push(surface_id);
                        let cfg = self.configure_size_for_toplevel(&target_pid, surface.wl_surface(), target_size);
                        let grant_activated = !self.host_game_mode || self.virtual_seats.contains_key(&target_pid);
                        self.last_toplevel_configure.insert(surface_id, cfg);
                        surface.with_pending_state(|s| {
                            Self::set_docked_toplevel_states(s, cfg, grant_activated);
                        });
                        surface.send_configure();
                        if grant_activated {
                            self.set_focus_surface_for_pane(&target_pid, Some(surface.wl_surface().clone()));
                        }
                        info!("[lotus-nest] matched toplevel {} (app_id='{}') to pane '{}'", surface_id, app_id, target_pid);
                    }
                }
            }
        }
        self.title_changed(surface);
    }

    fn move_request(
        &mut self,
        _surface: ToplevelSurface,
        _seat: WlSeat,
        _serial: Serial,
    ) {
        // Atrium owns dock geometry — ignore Chromium CSD move grabs.
    }

    fn resize_request(
        &mut self,
        _surface: ToplevelSurface,
        _seat: WlSeat,
        _serial: Serial,
        _edges: xdg_toplevel::ResizeEdge,
    ) {
        // Atrium owns dock geometry — ignore Chromium CSD resize grabs.
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        // Keep the docked/PiP pane size; just toggle State::Fullscreen so
        // video fullscreen (YouTube, Firefox --kiosk) stays active across
        // Overlay <-> Game Mode transitions.
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Fullscreen);
        });
        surface.send_configure();
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Fullscreen);
        });
        surface.send_configure();
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        let surface_id = unique_surface_id(surface.wl_surface());
        self.known_surfaces.insert(surface_id, surface.wl_surface().clone());

        let parent_surface = surface.get_parent_surface();
        let parent_id = parent_surface
            .as_ref()
            .map(unique_surface_id)
            .unwrap_or(0);

        let pane_id = {
            let s2p = self.surface_to_pane.lock();
            parent_surface
                .as_ref()
                .and_then(|p| s2p.get(&unique_surface_id(p)).cloned())
        }
        .or_else(|| {
            surface
                .wl_surface()
                .client()
                .and_then(|c| c.get_data::<ClientState>().and_then(|cs| cs.pane_id.clone()))
        })
        .or_else(|| {
            self.pane_registrations
                .lock()
                .iter()
                .find(|p| p.is_primary)
                .map(|p| p.pane_id.clone())
        })
        .unwrap_or_default();

        if !pane_id.is_empty() {
            self.surface_to_pane
                .lock()
                .insert(surface_id, pane_id.clone());
        }

        let parent_abs = if let Some(parent_rec) = self.popup_records.get(&parent_id) {
            (parent_rec.abs_x, parent_rec.abs_y)
        } else if let Some(ref p) = parent_surface {
            Self::window_geometry_offset(p)
        } else {
            (0, 0)
        };
        let pane_size = self.pane_target_size(&pane_id);
        let (rel, (abs_x, abs_y)) =
            compute_clamped_popup_geometry(positioner, parent_abs, pane_size);

        surface.with_pending_state(|state| {
            state.geometry = rel;
            state.positioner = positioner;
        });
        let _ = surface.send_configure();

        let (geo_offset_x, geo_offset_y) = Self::window_geometry_offset(surface.wl_surface());
        let record = PopupRecord {
            surface,
            pane_id: pane_id.clone(),
            parent_id,
            rel_x: rel.loc.x,
            rel_y: rel.loc.y,
            abs_x,
            abs_y,
            width: rel.size.w.max(1),
            height: rel.size.h.max(1),
            geo_offset_x,
            geo_offset_y,
            buf_w: 0,
            buf_h: 0,
            grabbed: false,
            mapped: false,
            dismissed: false,
        };
        let (render_x, render_y) = record.render_origin();
        self.popup_records.insert(surface_id, record);
        if !self.popup_order.contains(&surface_id) {
            self.popup_order.push(surface_id);
        }

        if !pane_id.is_empty() {
            let _ = self.event_sender.send(WaylandEvent::PopupConfigured {
                pane_id: pane_id.clone(),
                surface_id,
                x: render_x,
                y: render_y,
                width: rel.size.w.max(1) as u32,
                height: rel.size.h.max(1) as u32,
            });
            debug!(
                "[lotus-nest] popup {} positioned at ({}, {}) {}x{} (parent={}, pane='{}')",
                surface_id, render_x, render_y, rel.size.w, rel.size.h, parent_id, pane_id
            );
        }
    }

    fn grab(&mut self, surface: PopupSurface, _seat: WlSeat, _serial: Serial) {
        let surface_id = unique_surface_id(surface.wl_surface());
        if let Some(rec) = self.popup_records.get_mut(&surface_id) {
            rec.grabbed = true;
            debug!("[lotus-nest] popup {} acquired grab on pane '{}'", surface_id, rec.pane_id);
        }
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        let surface_id = unique_surface_id(surface.wl_surface());
        let Some((pane_id, parent_id)) = self
            .popup_records
            .get(&surface_id)
            .map(|r| (r.pane_id.clone(), r.parent_id))
        else {
            surface.send_repositioned(token);
            return;
        };
        let parent_abs = if let Some(parent_rec) = self.popup_records.get(&parent_id) {
            (parent_rec.abs_x, parent_rec.abs_y)
        } else if let Some(parent_surf) = self.known_surfaces.get(&parent_id) {
            Self::window_geometry_offset(parent_surf)
        } else {
            (0, 0)
        };
        let pane_size = self.pane_target_size(&pane_id);
        let (rel, (abs_x, abs_y)) =
            compute_clamped_popup_geometry(positioner, parent_abs, pane_size);

        surface.with_pending_state(|state| {
            state.geometry = rel;
            state.positioner = positioner;
        });
        surface.send_repositioned(token);

        if let Some(rec) = self.popup_records.get_mut(&surface_id) {
            rec.rel_x = rel.loc.x;
            rec.rel_y = rel.loc.y;
            rec.abs_x = abs_x;
            rec.abs_y = abs_y;
            rec.width = rel.size.w.max(1);
            rec.height = rel.size.h.max(1);
            let (rx, ry) = rec.render_origin();
            let _ = self.event_sender.send(WaylandEvent::PopupConfigured {
                pane_id,
                surface_id,
                x: rx,
                y: ry,
                width: rel.size.w.max(1) as u32,
                height: rel.size.h.max(1) as u32,
            });
        }
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        let surface_id = unique_surface_id(surface.wl_surface());
        self.cleanup_popup(surface_id);
    }
}
delegate_xdg_shell!(LotusWaylandState);

impl XdgDecorationHandler for LotusWaylandState {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        toplevel.send_configure();
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: zxdg_toplevel_decoration_v1::Mode) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        toplevel.send_configure();
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        toplevel.send_configure();
    }
}
delegate_xdg_decoration!(LotusWaylandState);

// 4. DMA-BUF protocol handler
impl BufferHandler for LotusWaylandState {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl DmabufHandler for LotusWaylandState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, _dmabuf: Dmabuf, notifier: ImportNotifier) {
        let _ = notifier.successful::<LotusWaylandState>();
    }

    fn new_surface_feedback(&mut self, _surface: &WlSurface, _global: &DmabufGlobal) -> Option<DmabufFeedback> {
        None
    }
}
delegate_dmabuf!(LotusWaylandState);

// 5. SHM protocol handler (fallback)
impl ShmHandler for LotusWaylandState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}
delegate_shm!(LotusWaylandState);

// 6. Seat protocol handler
impl SeatHandler for LotusWaylandState {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, _seat: &Seat<Self>, _focused: Option<&WlSurface>) {}

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        match image {
            CursorImageStatus::Hidden => {
                self.current_cursor_surface = None;
                self.emit_cursor(NestedCursor::Hidden);
            }
            CursorImageStatus::Named(icon) => {
                self.current_cursor_surface = None;
                self.emit_cursor(NestedCursor::Named(icon.name().to_string()));
            }
            CursorImageStatus::Surface(surface) => {
                self.current_cursor_surface = Some(surface.clone());
                // Buffer may arrive on a later commit — emit when pixels are ready.
                if let Some(cursor) = Self::cursor_from_surface(&surface) {
                    self.emit_cursor(cursor);
                }
            }
        }
    }
}
delegate_seat!(LotusWaylandState);

impl SelectionHandler for LotusWaylandState {
    type SelectionUserData = ();

    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: std::os::fd::OwnedFd,
        _seat: Seat<Self>,
        _user_data: &Self::SelectionUserData,
    ) {
        if ty == SelectionTarget::Clipboard && mime_type == "image/png" {
            if let Some(bytes) = self.clipboard_png.clone() {
                std::thread::spawn(move || {
                    use std::io::Write;
                    let mut file = std::fs::File::from(fd);
                    let _ = file.write_all(&bytes);
                });
            }
        }
    }
}
impl ClientDndGrabHandler for LotusWaylandState {}
impl ServerDndGrabHandler for LotusWaylandState {}
impl DataDeviceHandler for LotusWaylandState {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}
delegate_data_device!(LotusWaylandState);

impl TabletSeatHandler for LotusWaylandState {}
delegate_cursor_shape!(LotusWaylandState);

impl PointerConstraintsHandler for LotusWaylandState {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        // Activate immediately when the constrained surface already has pointer focus
        // (games typically lock on match start while still focused).
        // Use last_pointer_focus — do not call pointer.current_focus() while smithay
        // may already hold the PointerHandle (same deadlock class as cursor_image).
        // Overlay never arms locks — only the game seat in host game mode.
        let focused = self.last_pointer_focus.as_ref() == Some(surface);
        if !(focused && self.host_game_mode && self.surface_is_primary(surface)) {
            return;
        }
        with_pointer_constraint(surface, pointer, |constraint| {
            if let Some(c) = constraint {
                c.activate();
            }
        });
        self.emit_pointer_lock(true);
    }

    fn cursor_position_hint(
        &mut self,
        _surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        _location: Point<f64, Logical>,
    ) {
    }
}
delegate_pointer_constraints!(LotusWaylandState);
delegate_relative_pointer!(LotusWaylandState);
delegate_presentation!(LotusWaylandState);

impl LotusWaylandState {
    /// Bind an X11 window's wl_surface to the **primary/game** pane.
    fn is_splash_or_override_redirect(window: &X11Surface) -> bool {
        window.is_override_redirect()
            || matches!(
                window.window_type(),
                Some(smithay::xwayland::xwm::WmWindowType::Splash)
            )
    }

    ///
    /// All X11 (Proton/Wine) windows belong on the game pane at the fixed nested
    /// output size — never on Discord's dock. Steam helper 1×1 windows and
    /// override-redirect / splash windows must not claim the primary base surface.
    fn assign_x11_window_to_pane(&mut self, window: &X11Surface) -> (u32, u32) {
        // Always the virtual output (ATRIUM_GAME_*), not the lotus pane layout size.
        let w = self.target_size.0;
        let h = self.target_size.1;
        let title = window.title();
        let is_transient = Self::is_splash_or_override_redirect(window);

        let Some(wl_surface) = window.wl_surface() else {
            return (w, h);
        };

        let surface_id = unique_surface_id(&wl_surface);
        self.known_surfaces.insert(surface_id, wl_surface.clone());
        self.x11_surfaces.insert(surface_id, window.clone());

        if is_transient {
            self.splash_or_override_surfaces.lock().insert(surface_id);
        } else {
            self.splash_or_override_surfaces.lock().remove(&surface_id);
        }

        {
            let panes = self.pane_registrations.lock();
            let mut s2p = self.surface_to_pane.lock();
            if let Some(pane) = panes.iter().find(|p| p.is_primary) {
                if is_transient {
                    if pane.surface_id.load(Ordering::SeqCst) == surface_id {
                        pane.surface_id.store(u32::MAX, Ordering::SeqCst);
                    }
                    if pane.active_surface_id.load(Ordering::SeqCst) == surface_id {
                        pane.active_surface_id.store(u32::MAX, Ordering::SeqCst);
                    }
                } else {
                    // Keep active_surface on the largest/most recent real managed window.
                    let prev = pane.active_surface_id.load(Ordering::SeqCst);
                    let prev_was_transient = prev != u32::MAX
                        && self.splash_or_override_surfaces.lock().contains(&prev);
                    let promote = prev == u32::MAX
                        || prev_was_transient
                        || !title.is_empty()
                        || window.is_fullscreen();
                    if pane.surface_id.load(Ordering::SeqCst) == u32::MAX {
                        pane.surface_id.store(surface_id, Ordering::SeqCst);
                    }
                    if promote {
                        pane.active_surface_id.store(surface_id, Ordering::SeqCst);
                    }
                }
                s2p.insert(surface_id, pane.pane_id.clone());
                debug!(
                    "[lotus-nest] assigned X11 surface {} ({:?}) → primary '{}' at output {}x{} (transient={})",
                    surface_id, title, pane.pane_id, w, h, is_transient
                );
            }
        }

        if !is_transient {
            let focused_is_transient = self.focused_surface.as_ref().is_some_and(|s| {
                self.splash_or_override_surfaces
                    .lock()
                    .contains(&unique_surface_id(s))
            });
            if self.focused_surface.is_none() || window.is_fullscreen() || focused_is_transient {
                self.set_focus_surface(Some(wl_surface));
            }
        }
        (w, h)
    }

    fn configure_x11_to_pane(&mut self, window: &X11Surface, requested_size: Option<(u32, u32)>) {
        let (w, h) = self.assign_x11_window_to_pane(window);
        if window.is_override_redirect() {
            // Smithay rejects configure() on override-redirect windows; compositor centers it.
            return;
        }
        if Self::is_splash_or_override_redirect(window) {
            let geom = window.geometry();
            let (req_w, req_h) = requested_size.unwrap_or((
                if geom.size.w > 0 { geom.size.w as u32 } else { w / 2 },
                if geom.size.h > 0 { geom.size.h as u32 } else { h / 2 },
            ));
            let (cx, cy, cw, ch) = super::centered_rect_in_output(w, h, req_w, req_h);
            let _ = window.configure(Some(smithay::utils::Rectangle::new(
                (cx, cy).into(),
                (cw as i32, ch as i32).into(),
            )));
            return;
        }
        let _ = window.configure(Some(smithay::utils::Rectangle::new(
            (0, 0).into(),
            (w as i32, h as i32).into(),
        )));
        let _ = window.set_activated(true);
    }
}

// 7. XWayland shell protocol handler
impl XWaylandShellHandler for LotusWaylandState {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(
        &mut self,
        _xwm: XwmId,
        wl_surface: WlSurface,
        window: X11Surface,
    ) {
        debug!(
            "[lotus-nest] X11↔wl_surface associated (wl={})",
            unique_surface_id(&wl_surface)
        );
        self.configure_x11_to_pane(&window, None);
    }
}
delegate_xwayland_shell!(LotusWaylandState);

// 8. X11 Window Manager handler
impl XwmHandler for LotusWaylandState {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().unwrap()
    }

    fn new_window(&mut self, _xwm: XwmId, window: X11Surface) {
        debug!("[lotus-nest] X11 window created: {:?}", window.title());
    }

    fn new_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        debug!("[lotus-nest] X11 override-redirect window: {:?}", window.title());
    }

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let title = window.title();
        let class = window.class();
        let client_pid = window.get_client_pid().ok().or_else(|| window.pid());
        debug!(
            "[lotus-nest] mapping X11 window: {:?}, class: {:?}, pid: {:?}",
            title, class, client_pid
        );
        let _ = window.set_mapped(true);
        // wl_surface may not exist yet — surface_associated / map_window_notify retry.
        self.configure_x11_to_pane(&window, None);
    }

    fn map_window_notify(&mut self, _xwm: XwmId, window: X11Surface) {
        debug!(
            "[lotus-nest] X11 window mapped: {:?} (wl={})",
            window.title(),
            window
                .wl_surface()
                .map(|s| unique_surface_id(&s))
                .unwrap_or(0)
        );
        self.configure_x11_to_pane(&window, None);
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        debug!(
            "[lotus-nest] X11 override-redirect mapped: {:?}",
            window.title()
        );
        self.configure_x11_to_pane(&window, None);
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(wl_surface) = window.wl_surface() {
            let surface_id = unique_surface_id(&wl_surface);
            self.x11_surfaces.remove(&surface_id);
            let s2p = self.surface_to_pane.lock();
            if let Some(pane_id) = s2p.get(&surface_id) {
                let _ = self.event_sender.send(WaylandEvent::WindowClosed {
                    pane_id: pane_id.clone(),
                    surface_id,
                });
            }
        }
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.unmapped_window(_xwm, window);
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _x: Option<i32>,
        _y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<smithay::xwayland::xwm::Reorder>,
    ) {
        self.configure_x11_to_pane(&window, w.zip(h));
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _geometry: smithay::utils::Rectangle<i32, smithay::utils::Logical>,
        _above: Option<u32>,
    ) {}

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        debug!("[lotus-nest] X11 fullscreen_request: {:?}", window.title());
        let _ = window.set_fullscreen(true);
        self.configure_x11_to_pane(&window, None);
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let _ = window.set_fullscreen(false);
        self.configure_x11_to_pane(&window, None);
    }

    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let _ = window.set_maximized(true);
        self.configure_x11_to_pane(&window, None);
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        let _ = window.set_maximized(false);
        self.configure_x11_to_pane(&window, None);
    }

    fn resize_request(
        &mut self,
        _xwm: XwmId,
        _window: X11Surface,
        _button: u32,
        _edges: smithay::xwayland::xwm::ResizeEdge,
    ) {}

    fn move_request(&mut self, _xwm: XwmId, _window: X11Surface, _button: u32) {}
}

/// Scale up a dock rect uniformly while preserving aspect ratio when the client's
/// `min_size` exceeds `dock` on either axis so contain-fit fills 100% of the pane
/// without side/top pillarboxes.
pub fn aspect_matched_configure_size(dock: (u32, u32), min_size: (u32, u32)) -> (u32, u32) {
    let dw = dock.0.max(1);
    let dh = dock.1.max(1);
    if min_size.0 <= dw && min_size.1 <= dh {
        return (dw, dh);
    }
    let sx = if min_size.0 > dw {
        min_size.0 as f64 / dw as f64
    } else {
        1.0
    };
    let sy = if min_size.1 > dh {
        min_size.1 as f64 / dh as f64
    } else {
        1.0
    };
    let scale = sx.max(sy).min(4.0);
    let cw = ((dw as f64 * scale).round() as u32).max(min_size.0).max(1);
    let ch = ((dh as f64 * scale).round() as u32).max(min_size.1).max(1);
    (cw, ch)
}

pub fn clamp_popup_rect_within_pane(
    rel_x: i32,
    rel_y: i32,
    w: i32,
    h: i32,
    parent_abs: (i32, i32),
    pane_size: (u32, u32),
) -> (smithay::utils::Rectangle<i32, Logical>, (i32, i32)) {
    let pw = pane_size.0.max(1) as i32;
    let ph = pane_size.1.max(1) as i32;
    let cw = w.max(1).min(pw);
    let ch = h.max(1).min(ph);
    let abs_x = (parent_abs.0 + rel_x).clamp(0, (pw - cw).max(0));
    let abs_y = (parent_abs.1 + rel_y).clamp(0, (ph - ch).max(0));
    let rect = smithay::utils::Rectangle::new(
        (abs_x - parent_abs.0, abs_y - parent_abs.1).into(),
        (cw, ch).into(),
    );
    (rect, (abs_x, abs_y))
}

fn compute_clamped_popup_geometry(
    positioner: PositionerState,
    parent_abs: (i32, i32),
    pane_size: (u32, u32),
) -> (smithay::utils::Rectangle<i32, Logical>, (i32, i32)) {
    let pw = pane_size.0.max(1) as i32;
    let ph = pane_size.1.max(1) as i32;
    let target = smithay::utils::Rectangle::new(
        (-parent_abs.0, -parent_abs.1).into(),
        (pw, ph).into(),
    );
    let mut rel = positioner.get_unconstrained_geometry(target);
    let (clamped, abs) = clamp_popup_rect_within_pane(
        rel.loc.x,
        rel.loc.y,
        rel.size.w,
        rel.size.h,
        parent_abs,
        pane_size,
    );
    rel.loc = clamped.loc;
    rel.size = clamped.size;
    (rel, abs)
}

fn clamp_interior_pointer_pos(
    last: Option<Point<f64, Logical>>,
    w: f64,
    h: f64,
) -> Point<f64, Logical> {
    let w = w.max(1.0);
    let h = h.max(1.0);
    let center = Point::from((w * 0.5, h * 0.5));
    let Some(pos) = last else {
        return center;
    };
    if !pos.x.is_finite() || !pos.y.is_finite() {
        return center;
    }
    if w <= 2.0 || h <= 2.0 {
        return center;
    }
    Point::from((pos.x.clamp(1.0, w - 2.0), pos.y.clamp(1.0, h - 2.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_interior_pointer_pos_handles_center_and_borders() {
        assert_eq!(
            clamp_interior_pointer_pos(None, 1920.0, 1080.0),
            Point::from((960.0, 540.0))
        );
        assert_eq!(
            clamp_interior_pointer_pos(Some(Point::from((0.0, 0.0))), 1920.0, 1080.0),
            Point::from((1.0, 1.0))
        );
        assert_eq!(
            clamp_interior_pointer_pos(Some(Point::from((2500.0, 1200.0))), 1920.0, 1080.0),
            Point::from((1918.0, 1078.0))
        );
        assert_eq!(
            clamp_interior_pointer_pos(Some(Point::from((f64::NAN, 10.0))), 1280.0, 720.0),
            Point::from((640.0, 360.0))
        );
    }

    #[test]
    fn clamp_popup_rect_within_pane_keeps_menus_visible() {
        // In-bounds top-level popup
        let (rel, abs) = clamp_popup_rect_within_pane(100, 120, 200, 160, (0, 0), (800, 600));
        assert_eq!(abs, (100, 120));
        assert_eq!((rel.loc.x, rel.loc.y, rel.size.w, rel.size.h), (100, 120, 200, 160));

        // Right & bottom overflow clamped into pane
        let (rel, abs) = clamp_popup_rect_within_pane(700, 520, 200, 160, (0, 0), (800, 600));
        assert_eq!(abs, (600, 440));
        assert_eq!((rel.loc.x, rel.loc.y), (600, 440));

        // Negative position clamped to (0, 0)
        let (rel, abs) = clamp_popup_rect_within_pane(-30, -20, 150, 80, (10, 10), (800, 600));
        assert_eq!(abs, (0, 0));
        assert_eq!((rel.loc.x, rel.loc.y), (-10, -10));

        // Nested submenu accumulates parent offset and still respects pane bounds
        let (rel, abs) = clamp_popup_rect_within_pane(180, 40, 220, 200, (500, 300), (800, 600));
        assert_eq!(abs, (580, 340));
        assert_eq!((rel.loc.x, rel.loc.y), (80, 40));

        // Oversized popup clamped to pane size
        let (rel, abs) = clamp_popup_rect_within_pane(50, 50, 1200, 900, (0, 0), (800, 600));
        assert_eq!(abs, (0, 0));
        assert_eq!((rel.size.w, rel.size.h), (800, 600));
    }

    #[test]
    fn aspect_matched_configure_size_eliminates_pillarbox_and_preserves_native_fit() {
        // 1080p overlay dock constrained by Electron 940x500 min size
        let c1080 = aspect_matched_configure_size((1878, 469), (940, 500));
        assert_eq!(c1080, (2002, 500));
        let dock_ar = 1878.0 / 469.0;
        let cfg_ar = c1080.0 as f64 / c1080.1 as f64;
        assert!((dock_ar - cfg_ar).abs() < 0.005);

        // 900p and 720p overlay docks
        assert_eq!(aspect_matched_configure_size((1564, 402), (940, 500)), (1945, 500));
        assert_eq!(aspect_matched_configure_size((1248, 320), (940, 500)), (1950, 500));

        // Narrow drawer constrained by min_width 940
        assert_eq!(aspect_matched_configure_size((600, 800), (940, 500)), (940, 1253));

        // 1440p overlay dock already exceeds min size -> unchanged
        assert_eq!(aspect_matched_configure_size((2504, 648), (940, 500)), (2504, 648));

        // Terminal / unconstrained client -> unchanged
        assert_eq!(aspect_matched_configure_size((1878, 469), (0, 0)), (1878, 469));
    }

    #[test]
    fn match_app_id_selects_case_insensitive_registration() {
        let panes = vec![
            ("game".to_string(), true, None),
            ("yt".to_string(), false, Some("atrium-yt".to_string())),
        ];
        let find_match = |app_id: &str| {
            panes
                .iter()
                .position(|(_, _, m)| m.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(app_id)))
                .or_else(|| panes.iter().position(|(_, primary, _)| *primary))
        };
        assert_eq!(find_match("ATRIUM-YT"), Some(1));
        assert_eq!(find_match("atrium-yt"), Some(1));
        assert_eq!(find_match("other-app"), Some(0));
    }

    #[test]
    fn keep_alive_partition_tracks_hidden_keep_alive_panes() {
        let mut hidden: HashSet<String> = HashSet::new();
        let mut keep_alive: HashSet<String> = HashSet::new();
        keep_alive.insert("yt".to_string());
        hidden.insert("yt".to_string());
        hidden.insert("chat".to_string());

        let is_visible_drain = |pid: &str| !hidden.contains(pid);
        let is_keep_alive_drain = |pid: &str| hidden.contains(pid) && keep_alive.contains(pid);

        assert!(!is_visible_drain("yt"));
        assert!(!is_visible_drain("chat"));
        assert!(is_visible_drain("game"));
        assert!(is_keep_alive_drain("yt"));
        assert!(!is_keep_alive_drain("chat"));
        assert!(!is_keep_alive_drain("game"));
    }

    #[test]
    fn point_in_surface_rect_checks_bounds_strictly() {
        assert!(point_in_surface_rect(10.0, 20.0, 10, 20, 100, 50));
        assert!(point_in_surface_rect(109.9, 69.9, 10, 20, 100, 50));
        assert!(!point_in_surface_rect(110.0, 20.0, 10, 20, 100, 50));
        assert!(!point_in_surface_rect(10.0, 70.0, 10, 20, 100, 50));
        assert!(!point_in_surface_rect(9.9, 20.0, 10, 20, 100, 50));
        assert!(!point_in_surface_rect(10.0, 20.0, 10, 20, 0, 50));
        assert!(!point_in_surface_rect(10.0, 20.0, 10, 20, 100, -1));
    }

    #[test]
    fn subsurface_and_popup_stacking_selects_expected_layer() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum TargetKind {
            PopupSubsurface(&'static str),
            Popup(&'static str),
            ToplevelSubsurface(&'static str),
            Toplevel,
        }

        struct Layer {
            id: &'static str,
            rect: (i32, i32, i32, i32),
            accepts_input: bool,
            is_popup: bool,
            has_popup_ancestor: bool,
        }

        let pick_target = |layers: &[Layer], x: f64, y: f64| -> TargetKind {
            for layer in layers.iter().rev() {
                if !layer.is_popup
                    && layer.has_popup_ancestor
                    && point_in_surface_rect(x, y, layer.rect.0, layer.rect.1, layer.rect.2, layer.rect.3)
                    && layer.accepts_input
                {
                    return TargetKind::PopupSubsurface(layer.id);
                }
            }
            for layer in layers.iter().rev() {
                if layer.is_popup
                    && point_in_surface_rect(x, y, layer.rect.0, layer.rect.1, layer.rect.2, layer.rect.3)
                    && layer.accepts_input
                {
                    return TargetKind::Popup(layer.id);
                }
            }
            for layer in layers.iter().rev() {
                if !layer.is_popup
                    && !layer.has_popup_ancestor
                    && point_in_surface_rect(x, y, layer.rect.0, layer.rect.1, layer.rect.2, layer.rect.3)
                    && layer.accepts_input
                {
                    return TargetKind::ToplevelSubsurface(layer.id);
                }
            }
            TargetKind::Toplevel
        };

        let layers = vec![
            Layer {
                id: "permission_bubble",
                rect: (20, 20, 320, 140),
                accepts_input: true,
                is_popup: false,
                has_popup_ancestor: false,
            },
            Layer {
                id: "tooltip",
                rect: (20, 20, 120, 30),
                accepts_input: false,
                is_popup: false,
                has_popup_ancestor: false,
            },
            Layer {
                id: "context_menu",
                rect: (250, 50, 180, 200),
                accepts_input: true,
                is_popup: true,
                has_popup_ancestor: false,
            },
            Layer {
                id: "menu_video_subsurface",
                rect: (260, 60, 100, 40),
                accepts_input: true,
                is_popup: false,
                has_popup_ancestor: true,
            },
        ];

        // Interactive permission bubble wins over toplevel; click-through tooltip on top is transparent.
        assert_eq!(pick_target(&layers, 30.0, 30.0), TargetKind::ToplevelSubsurface("permission_bubble"));
        assert_eq!(pick_target(&layers, 180.0, 100.0), TargetKind::ToplevelSubsurface("permission_bubble"));
        // Overlapping xdg_popup wins over toplevel subsurface.
        assert_eq!(pick_target(&layers, 280.0, 120.0), TargetKind::Popup("context_menu"));
        // Subsurface parented to popup wins over popup itself.
        assert_eq!(pick_target(&layers, 280.0, 70.0), TargetKind::PopupSubsurface("menu_video_subsurface"));
        // Outside all popups/subsurfaces falls through to toplevel.
        assert_eq!(pick_target(&layers, 600.0, 400.0), TargetKind::Toplevel);
    }
}
