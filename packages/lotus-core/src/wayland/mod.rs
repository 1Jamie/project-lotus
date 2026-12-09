//! Embedded nested Wayland sub-compositor for Lotus (nest).

pub mod dmabuf;
pub mod input_pipe;
pub mod presentation_handoff;
pub mod server;
pub mod vsync_latch;

use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use crossbeam_channel::{unbounded, Receiver, Sender};
use log::{debug, error, info, warn};
use parking_lot::Mutex as ParkingMutex;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::ping::{make_ping, Ping, PingSource};
use smithay::reexports::calloop::{EventLoop, Interest, Mode};
use smithay::reexports::wayland_server::ListeningSocket;
use smithay::reexports::wayland_server::Display;
use smithay::xwayland::{XWayland, XWaylandEvent};

pub use dmabuf::{DmabufFrameDescriptor, EglDmaBufImporter, ImportedTexture, GL_TEXTURE_EXTERNAL_OES};
pub use server::{LotusWaylandState, NestedCursor, WaylandEvent};

pub enum WaylandCommand {
    FrameDone { timestamp_ms: u32 },
    /// Just-in-Time FrameDone released at `release_at_ns` (CLOCK_MONOTONIC).
    ScheduleFrameDone { release_at_ns: u64 },
    ReleasePreviousBuffer,
    /// Locked vsync: `seq` is on screen. Release client buffers strictly older than it.
    FramePresented { surface_id: u32, seq: u64 },
    /// Sample fence has retired. Release pins strictly older than the frame
    /// on screen so the client swapchain is not stuck across a missed flip.
    ReleaseRetiredHolds,
    /// Present queue skipped these commits. Free them unless they are on screen.
    ReleaseSkipped { surface_id: u32, seqs: Vec<u64> },
    Resize { width: u32, height: u32 },
    /// Update nested wl_output Mode.refresh (millihertz) to match host monitor.
    SetOutputRefresh { millihertz: u32 },
    ResizePane { pane_id: String, width: u32, height: u32 },
    SetPaneVisible { pane_id: String, visible: bool },
    SetPaneKeepAlive { pane_id: String, keep_alive: bool },
    SendPaneActivityHeartbeat { pane_id: String, x: f64, y: f64 },
    KeyboardKey { keycode: u32, pressed: bool },
    PointerMotion { x: f64, y: f64 },
    PointerMotionForPane { pane_id: String, x: f64, y: f64 },
    /// Atomic relative delta + mouse button event from evdev (flick-then-click order).
    PointerButtonWithDelta {
        dx: f64,
        dy: f64,
        button: u32,
        pressed: bool,
        timestamp_ns: u64,
    },
    PointerButton { button: u32, pressed: bool },
    PointerButtonForPane {
        pane_id: String,
        x: f64,
        y: f64,
        button: u32,
        pressed: bool,
    },
    PointerAxis {
        horizontal: f64,
        vertical: f64,
        /// Wayland `axis_value120` (120 = one wheel detent). `None` = continuous/pixel.
        v120_horizontal: Option<i32>,
        v120_vertical: Option<i32>,
        /// `true` = `AxisSource::Wheel`, `false` = `AxisSource::Continuous`.
        wheel: bool,
    },
    PointerAxisForPane {
        pane_id: String,
        x: f64,
        y: f64,
        horizontal: f64,
        vertical: f64,
        v120_horizontal: Option<i32>,
        v120_vertical: Option<i32>,
        wheel: bool,
    },
    TouchDownForPane {
        pane_id: String,
        slot: u32,
        x: f64,
        y: f64,
        time_ms: u32,
    },
    TouchMotionForPane {
        pane_id: String,
        slot: u32,
        x: f64,
        y: f64,
        time_ms: u32,
    },
    TouchUp {
        slot: u32,
        time_ms: u32,
    },
    TouchFrame,
    TouchCancel,
    KeyboardKeyForPane {
        pane_id: String,
        keycode: u32,
        pressed: bool,
    },
    /// UTF-8 from the host text-input-v3 commit, injected as key taps.
    TextForPane { pane_id: String, text: String },
    SetFocusSurface { surface_id: u32 },
    /// Keyboard focus via `surface_for_pane` (same target as pointer).
    FocusKeyboardPane { pane_id: String },
    /// Drop seat keyboard focus (game-mode: overlay apps must look unfocused).
    ClearKeyboardFocus,
    /// Drop pointer focus so overlay clients get wl_pointer.leave (Electron blur).
    ClearPointerFocus,
    /// Re-arm the primary lock after keyboard focus is back on the game.
    ReactivatePrimaryPointerConstraints,
    /// xdg_toplevel Activated / X11 set_activated for a pane's surfaces.
    SetPaneActivated { pane_id: String, activated: bool },
    /// Host atrium game-mode flag — nested clients must not steal Activated while true.
    SetHostGameMode { enabled: bool },
    /// Dismiss grabbed popups on all panes except `keep_pane_id`.
    DismissPopupsExcept { keep_pane_id: Option<String> },
    AddPaneListener { pane_id: String, socket: ListeningSocket },
    UnregisterPane { pane_id: String },
    SetClipboardImage(Vec<u8>),
    Shutdown,
}

#[derive(Clone)]
pub struct PaneRegistration {
    pub pane_id: String,
    pub is_primary: bool,
    /// Non-primary: xdg configure tracks the host dock rect (default for overlays).
    pub follow_dock: bool,
    /// Fixed client resolution when `follow_dock` is false.
    pub configured_client_size: Option<(u32, u32)>,
    pub target_size: (u32, u32),
    /// Last size we pushed via xdg_toplevel configure (skip redundant resizes).
    pub last_configured_size: Arc<ParkingMutex<(u32, u32)>>,
    pub slot: Arc<ParkingMutex<ExternalSurfaceSlot>>,
    pub child_pid: Option<u32>,
    pub surface_id: Arc<AtomicU32>,
    pub active_surface_id: Arc<AtomicU32>,
    pub shm_texture: Arc<ParkingMutex<Option<glow::Texture>>>,
    pub match_app_id: Option<String>,
}

/// Live texture slot for an `xdg_popup` layered above its owning pane.
pub struct ExternalPopupSlot {
    pub surface_id: u32,
    pub x: i32,
    pub y: i32,
    pub texture: Option<glow::Texture>,
    pub egl_image: usize,
    pub target: u32,
    pub is_external_oes: bool,
    pub width: u32,
    pub height: u32,
    pub y_inverted: bool,
}

/// Mailbox slot holding the latest committed game frame.
/// Decouples game frametimes from Lotus DOM layout transactions.
pub struct ExternalSurfaceSlot {
    pub current_texture: Option<glow::Texture>,
    /// EGLImageKHR backing `current_texture` for DMA-BUF imports (0 = none).
    /// Stored as usize so the slot stays `Send` across the nest threads.
    /// Must be destroyed with the texture — each import used to leak both and
    /// climb host anon RSS (~11MB/min under SoftFifo at game Hz).
    pub current_egl_image: usize,
    pub target: u32,
    pub is_external_oes: bool,
    pub width: u32,
    pub height: u32,
    pub y_inverted: bool,
    pub frame_counter: u64,
    pub last_frame_time_ms: f32,
    pub current_fps: f32,
    pub rolling_frametimes: Vec<f32>,
    pub last_frame_instant: Option<std::time::Instant>,
    pub stats_updated: bool,
    /// DMA-BUF commit → commit (matches Steam overlay cadence).
    pub ingest_fps: f32,
    pub rolling_ingest_ms: Vec<f32>,
    pub last_ingest_instant: Option<std::time::Instant>,
    pub commit_counter: u64,
    /// Host eglSwapBuffers cadence (felt photons).
    pub present_fps: f32,
    pub rolling_present_ms: Vec<f32>,
    pub last_present_instant: Option<std::time::Instant>,
    pub present_counter: u64,
    /// Commits imported since the last host swap (rolling coalesce ratio).
    pub ingest_since_present: u32,
    pub last_commits_per_swap: f32,
    /// When `Some((out_w, out_h))`, the surface is a splash / override-redirect
    /// window and should render centered inside the virtual output rather than stretched.
    pub center_in_output: Option<(u32, u32)>,
    /// Client-declared `xdg_surface.set_window_geometry` `(x, y, w, h)` to crop CSD shadows.
    pub window_geometry: Option<(i32, i32, u32, u32)>,
    /// Active `xdg_popup` child textures rendered above this pane.
    pub popups: Vec<ExternalPopupSlot>,
}

impl ExternalSurfaceSlot {
    /// Visible content rectangle `(x, y, w, h)` inside the buffer, trimming any CSD shadow padding.
    pub fn effective_content_rect(&self) -> (i32, i32, u32, u32) {
        let bw = self.width.max(1);
        let bh = self.height.max(1);
        if let Some((gx, gy, gw, gh)) = self.window_geometry {
            let cx = gx.clamp(0, bw as i32 - 1);
            let cy = gy.clamp(0, bh as i32 - 1);
            let max_w = (bw as i32 - cx).max(1) as u32;
            let max_h = (bh as i32 - cy).max(1) as u32;
            let cw = gw.clamp(1, max_w);
            let ch = gh.clamp(1, max_h);
            (cx, cy, cw, ch)
        } else {
            (0, 0, bw, bh)
        }
    }
}

impl Default for ExternalSurfaceSlot {
    fn default() -> Self {
        Self {
            current_texture: None,
            current_egl_image: 0,
            target: glow::TEXTURE_2D,
            is_external_oes: false,
            width: 0,
            height: 0,
            y_inverted: false,
            frame_counter: 0,
            last_frame_time_ms: 0.0,
            current_fps: 0.0,
            rolling_frametimes: Vec::new(),
            last_frame_instant: None,
            stats_updated: false,
            ingest_fps: 0.0,
            rolling_ingest_ms: Vec::new(),
            last_ingest_instant: None,
            commit_counter: 0,
            present_fps: 0.0,
            rolling_present_ms: Vec::new(),
            last_present_instant: None,
            present_counter: 0,
            ingest_since_present: 0,
            last_commits_per_swap: 0.0,
            center_in_output: None,
            window_geometry: None,
            popups: Vec::new(),
        }
    }
}

/// Guard non-primary pane frame presentation so auxiliary surfaces (tooltips,
/// unattached overlays, helper windows) cannot overwrite the active toplevel texture.
pub(crate) fn should_apply_non_primary_frame(active_sid: &AtomicU32, surface_id: u32) -> bool {
    let active = active_sid.load(Ordering::SeqCst);
    if active == u32::MAX {
        active_sid.store(surface_id, Ordering::SeqCst);
        true
    } else {
        active == surface_id
    }
}

/// Grace window after the primary child process group exits with zero managed
/// base surfaces before tearing down the host window.
pub const PRIMARY_EXIT_GRACE_MS: u64 = 1500;

/// Compute `(x, y, w, h)` centered inside a virtual output of `output_w × output_h`,
/// clamping `win_w`/`win_h` to `1..=output`.
pub fn centered_rect_in_output(output_w: u32, output_h: u32, win_w: u32, win_h: u32) -> (i32, i32, u32, u32) {
    let ow = output_w.max(1);
    let oh = output_h.max(1);
    let cw = win_w.max(1).min(ow);
    let ch = win_h.max(1).min(oh);
    let x = ((ow - cw) / 2) as i32;
    let y = ((oh - ch) / 2) as i32;
    (x, y, cw, ch)
}

/// Shared primary lifecycle state coordinating the child process-group reaper,
/// the nested Wayland server loop, and `pump_frames`.
#[derive(Clone)]
pub struct PrimaryExitTracker {
    window_id: String,
    panes: Arc<ParkingMutex<Vec<PaneRegistration>>>,
    surface_to_pane: Arc<ParkingMutex<std::collections::HashMap<u32, String>>>,
    splash_or_override_surfaces: Arc<ParkingMutex<std::collections::HashSet<u32>>>,
    primary_ever_presented: Arc<AtomicBool>,
    primary_group_alive: Arc<AtomicBool>,
    primary_empty_since: Arc<ParkingMutex<Option<std::time::Instant>>>,
    primary_exit_requested: Arc<AtomicBool>,
}

impl PrimaryExitTracker {
    fn new(
        window_id: String,
        panes: Arc<ParkingMutex<Vec<PaneRegistration>>>,
        surface_to_pane: Arc<ParkingMutex<std::collections::HashMap<u32, String>>>,
        splash_or_override_surfaces: Arc<ParkingMutex<std::collections::HashSet<u32>>>,
    ) -> Self {
        Self {
            window_id,
            panes,
            surface_to_pane,
            splash_or_override_surfaces,
            primary_ever_presented: Arc::new(AtomicBool::new(false)),
            primary_group_alive: Arc::new(AtomicBool::new(false)),
            primary_empty_since: Arc::new(ParkingMutex::new(None)),
            primary_exit_requested: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_primary_group_alive(&self, alive: bool) {
        self.primary_group_alive.store(alive, Ordering::SeqCst);
        if alive {
            *self.primary_empty_since.lock() = None;
        }
    }

    pub fn is_primary_group_alive(&self) -> bool {
        self.primary_group_alive.load(Ordering::SeqCst)
    }

    pub fn primary_ever_presented(&self) -> bool {
        self.primary_ever_presented.load(Ordering::SeqCst)
    }

    pub fn note_primary_presented(&self) {
        self.primary_ever_presented.store(true, Ordering::SeqCst);
        *self.primary_empty_since.lock() = None;
    }

    pub fn primary_pane_id(&self) -> Option<String> {
        self.panes
            .lock()
            .iter()
            .find(|p| p.is_primary)
            .map(|p| p.pane_id.clone())
    }

    /// Count active surfaces on the primary pane that are managed top-levels
    /// (excluding override-redirect / splash surfaces).
    pub fn count_managed_primary_surfaces(&self) -> usize {
        let Some(primary_id) = self.primary_pane_id() else {
            return 0;
        };
        let s2p = self.surface_to_pane.lock();
        let splash = self.splash_or_override_surfaces.lock();
        s2p.iter()
            .filter(|(sid, pid)| pid.as_str() == primary_id && !splash.contains(sid))
            .count()
    }

    pub fn on_surface_closed(&self, pane_id: &str, surface_id: u32) {
        self.on_surface_closed_at(pane_id, surface_id, std::time::Instant::now());
    }

    pub fn on_surface_closed_at(&self, pane_id: &str, surface_id: u32, now: std::time::Instant) {
        let mut was_active = false;
        {
            let mut s2p = self.surface_to_pane.lock();
            s2p.remove(&surface_id);
        }
        let was_splash = self.splash_or_override_surfaces.lock().remove(&surface_id);
        {
            let panes = self.panes.lock();
            if let Some(p) = panes.iter().find(|p| p.pane_id == pane_id) {
                if p.surface_id.load(Ordering::SeqCst) == surface_id {
                    p.surface_id.store(u32::MAX, Ordering::SeqCst);
                }
                if p.active_surface_id.load(Ordering::SeqCst) == surface_id {
                    p.active_surface_id.store(u32::MAX, Ordering::SeqCst);
                    was_active = true;
                }
            }
        }

        let Some(primary_id) = self.primary_pane_id() else {
            return;
        };
        if pane_id != primary_id || was_splash {
            return;
        }
        if !self.primary_ever_presented.load(Ordering::SeqCst) {
            return;
        }
        if self.primary_group_alive.load(Ordering::SeqCst) {
            return;
        }
        let remaining = self.count_managed_primary_surfaces();
        if (was_active || remaining == 0) && remaining == 0 {
            let mut empty = self.primary_empty_since.lock();
            if empty.is_none() {
                info!(
                    "[lotus-nest] primary managed windows gone (active={}, remaining={}) — arming {}ms exit grace",
                    was_active, remaining, PRIMARY_EXIT_GRACE_MS
                );
                *empty = Some(now);
            }
        }
    }

    pub fn should_exit_after_grace(
        &self,
        now: std::time::Instant,
        grace: Duration,
    ) -> bool {
        if self.primary_exit_requested.load(Ordering::SeqCst) {
            return false;
        }
        if !self.primary_ever_presented.load(Ordering::SeqCst) {
            return false;
        }
        if self.primary_group_alive.load(Ordering::SeqCst)
            || self.count_managed_primary_surfaces() > 0
        {
            *self.primary_empty_since.lock() = None;
            return false;
        }
        let mut empty = self.primary_empty_since.lock();
        match *empty {
            Some(since) => now.saturating_duration_since(since) >= grace,
            None => {
                *empty = Some(now);
                false
            }
        }
    }

    pub fn request_exit(&self) {
        if self
            .primary_exit_requested
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        info!(
            "[lotus-nest] primary game gone — closing atrium window '{}'",
            self.window_id
        );
        if let Some(proxy) = crate::app::EVENT_LOOP_PROXY.get() {
            let _ = proxy.send_event(crate::app::EngineCommand::CloseWindow(
                self.window_id.clone(),
            ));
        }
    }
}

enum QueuedFrame {
    Dma(DmabufFrameDescriptor),
    Shm {
        width: u32,
        height: u32,
        stride: u32,
        data: Vec<u8>,
    },
}

pub struct LotusWaylandServer {
    pub socket_name: String,
    pub socket_path: Option<PathBuf>,
    pub runtime_dir: PathBuf,
    /// Host atrium window id — used to CloseWindow when the primary game exits.
    pub window_id: String,
    /// Fixed nested wl_output / X11 screen size (game render resolution).
    /// Pane layout size is independent — we letterbox this buffer into the pane.
    pub output_size: (u32, u32),
    /// Host monitor refresh in millihertz — drives nested wl_output + present pacing.
    pub refresh_rate_millihertz: Arc<AtomicU32>,
    pub x11_display: Arc<AtomicU32>,
    pub event_receiver: Receiver<WaylandEvent>,
    pub command_sender: Sender<WaylandCommand>,
    command_ping: Ping,
    relative_acc: Arc<input_pipe::SharedRelativeAccumulator>,
    pub importer: EglDmaBufImporter,
    pub slot: Arc<ParkingMutex<ExternalSurfaceSlot>>,
    pub shm_texture: Option<glow::Texture>,
    pub panes: Arc<ParkingMutex<Vec<PaneRegistration>>>,
    pub surface_to_pane: Arc<ParkingMutex<std::collections::HashMap<u32, String>>>,
    splash_or_override_surfaces: Arc<ParkingMutex<std::collections::HashSet<u32>>>,
    exit_tracker: PrimaryExitTracker,
    thread_handle: Option<thread::JoinHandle<()>>,
    pub presentation_handoff: presentation_handoff::SharedPresentationHandoff,
    /// Locked-vsync commits not yet handed to a present, oldest first.
    vsync_latches: std::collections::HashMap<u32, vsync_latch::VsyncFrameLatch<QueuedFrame>>,
    /// Seqs imported into a GL texture this pump, released only after swap.
    awaiting_present: Vec<(u32, u64)>,
    /// Active `xdg_popup` surface_id -> owning `pane_id`.
    popup_panes: std::collections::HashMap<u32, String>,
    /// Latest `xdg_surface.set_window_geometry` per `surface_id`.
    surface_geometries: std::collections::HashMap<u32, Option<(i32, i32, u32, u32)>>,
    /// Expired GL textures and EGLImageKHR handles queued for render-thread deletion.
    pending_gl_cleanup: Arc<ParkingMutex<(Vec<glow::Texture>, Vec<usize>)>>,
}

/// Gamescope-style nested render size. Defaults 1920×1080; override via
/// `NestConfig.gameWidth` / `NestConfig.gameHeight`.
pub fn nest_game_output_size() -> (u32, u32) {
    let cfg = crate::nest_config::get();
    let w = cfg.game_width.unwrap_or(1920);
    let h = cfg.game_height.unwrap_or(1080);
    (w.max(1), h.max(1))
}

fn pane_wayland_socket_name(pane_id: &str, is_primary: bool) -> String {
    if is_primary {
        return "wayland-0".to_string();
    }
    let safe: String = pane_id
        .chars()
        .map(|c| if c == ':' || c == '/' { '_' } else { c })
        .collect();
    format!("wayland-{safe}")
}

impl Drop for LotusWaylandServer {
    fn drop(&mut self) {
        info!("[lotus-nest] tearing down nested Wayland session");
        self.send_command(WaylandCommand::Shutdown);
        if let Some(handle) = self.thread_handle.take() {
            // Xwayland/clients should exit once the socket closes; don't hang forever.
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = handle.join();
                let _ = tx.send(());
            });
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
        // Host-runtime symlinks: Proton uses wayland-nest-<session>. Each
        // non-primary pane uses its own socket name so clients do not retarget
        // each other.
        if let Ok(host_runtime) = std::env::var("XDG_RUNTIME_DIR") {
            let host_dir = PathBuf::from(&host_runtime);
            if let Some(name) = self.runtime_dir.file_name().and_then(|s| s.to_str()) {
                let link = host_dir.join(format!("wayland-nest-{}", name));
                let _ = std::fs::remove_file(&link);
            }
            for pane in self.panes.lock().iter() {
                if pane.is_primary {
                    continue;
                }
                let link = host_dir.join(pane_wayland_socket_name(&pane.pane_id, false));
                let is_link = std::fs::symlink_metadata(&link)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if is_link {
                    let _ = std::fs::remove_file(&link);
                }
            }
        }
        if self.runtime_dir.exists() {
            let _ = std::fs::remove_dir_all(&self.runtime_dir);
        }
    }
}

#[inline]
fn monotonic_ms() -> u32 {
    (crate::pacing::clock_monotonic_ns() / 1_000_000) as u32
}

fn emit_relative_delta(
    state: &mut server::LotusWaylandState,
    carry: &mut input_pipe::WlFixedCarry,
    dx: f64,
    dy: f64,
    utime_us: u64,
) {
    let Some((qx, qy)) = carry.quantize(dx, dy) else {
        return;
    };
    if let Some(pointer) = state.seat.get_pointer() {
        // Prefer last pointer focus (enter target) over keyboard-sticky focused_surface.
        let focus = state
            .last_pointer_focus
            .clone()
            .or_else(|| state.focused_surface.clone())
            .map(|s| (s, (0.0, 0.0).into()));
        pointer.relative_motion(
            state,
            focus,
            &smithay::input::pointer::RelativeMotionEvent {
                delta: (qx, qy).into(),
                delta_unaccel: (qx, qy).into(),
                utime: utime_us,
            },
        );
        pointer.frame(state);
    }
}

fn drain_atomic_relative(
    state: &mut server::LotusWaylandState,
    acc: &input_pipe::SharedRelativeAccumulator,
    carry: &mut input_pipe::WlFixedCarry,
    before_frame_done: bool,
) {
    let Some(d) = acc.drain() else {
        return;
    };
    let now_ns = crate::pacing::clock_monotonic_ns();
    let age_ns = if d.last_input_ns > 0 {
        Some(now_ns.saturating_sub(d.last_input_ns))
    } else {
        None
    };
    emit_relative_delta(state, carry, d.dx, d.dy, d.last_input_ns / 1_000);
    crate::pacing::note_input_drain(
        d.samples,
        age_ns,
        before_frame_done,
        crate::pacing::last_jit_delay_ns(),
    );
}

fn fire_frame_done(
    state: &mut server::LotusWaylandState,
    acc: &input_pipe::SharedRelativeAccumulator,
    carry: &mut input_pipe::WlFixedCarry,
    last_host_frame_done: &mut std::time::Instant,
) {
    // Always flush newest accumulated hardware deltas in the same write as FrameDone.
    drain_atomic_relative(state, acc, carry, true);
    let now_ns = crate::pacing::clock_monotonic_ns();
    let now_ms = (now_ns / 1_000_000) as u32;
    state.send_frame_callbacks(now_ms);
    state.send_presentation_feedback(now_ms);
    crate::pacing::note_frame_done_sent(now_ns);
    *last_host_frame_done = std::time::Instant::now();
}

/// Apply coalesced absolute pointer motion.
fn flush_coalesced_pointer(
    state: &mut server::LotusWaylandState,
    pending_motion_global: &mut Option<(f64, f64)>,
    pending_motion_pane: &mut Option<(String, f64, f64)>,
) {
    if let Some((x, y)) = pending_motion_global.take() {
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        let now_ms = monotonic_ms();
        // Stamp before motion — cursor_image must not re-enter PointerHandle.
        state.last_pointer_focus = state.focused_surface.clone();
        if let Some(pointer) = state.seat.get_pointer() {
            let location = (x, y).into();
            let focus = state
                .focused_surface
                .clone()
                .map(|s| (s, (0.0, 0.0).into()));
            pointer.motion(
                state,
                focus,
                &smithay::input::pointer::MotionEvent {
                    location,
                    serial,
                    time: now_ms,
                },
            );
            pointer.frame(state);
        }
    }
    if let Some((pane_id, x, y)) = pending_motion_pane.take() {
        state.dispatch_pointer_motion_to_pane(&pane_id, x, y);
    }
}

impl LotusWaylandServer {
    /// Start the nested Wayland sub-compositor and Xwayland server in a background thread.
    ///
    /// `target_width`×`target_height` is the **virtual output** size the game renders at
    /// (like gamescope `-W -H`), not the lotus pane/window size.
    /// `refresh_rate_millihertz` should match the host monitor (e.g. 60000 for 60 Hz).
    pub fn start(
        window_id: String,
        target_width: u32,
        target_height: u32,
        refresh_rate_millihertz: u32,
    ) -> Result<Self, String> {
        let (event_tx, event_rx) = unbounded::<WaylandEvent>();
        let (cmd_tx, cmd_rx) = unbounded::<WaylandCommand>();
        let (cmd_ping, cmd_ping_source) = make_ping()
            .map_err(|e| format!("Failed to create Wayland command ping: {}", e))?;
        let output_size = (target_width.max(1), target_height.max(1));
        let refresh_rate_millihertz = refresh_rate_millihertz.max(1);
        info!(
            "[lotus-nest] nested output (game render size) {}x{} @ {:.0}Hz",
            output_size.0,
            output_size.1,
            refresh_rate_millihertz as f32 / 1000.0
        );

        // Isolated hermetic runtime directory for this nested sub-compositor session
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let session_token = format!("{}-{}", std::process::id(), now_ns);
        let runtime_dir = std::env::temp_dir().join(format!("lotus-nest-{}", session_token));
        let _ = std::fs::create_dir_all(&runtime_dir);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700));
        }

        // Symlink audio / IPC sockets from host XDG_RUNTIME_DIR if present so child apps have audio
        if let Ok(host_runtime) = std::env::var("XDG_RUNTIME_DIR") {
            let host_dir = PathBuf::from(host_runtime);
            let host_pw = host_dir.join("pipewire-0");
            if host_pw.exists() {
                let _ = std::os::unix::fs::symlink(&host_pw, runtime_dir.join("pipewire-0"));
            }
            let host_pulse = host_dir.join("pulse");
            if host_pulse.exists() {
                let _ = std::os::unix::fs::symlink(&host_pulse, runtime_dir.join("pulse"));
            }
        }

        let socket_path = runtime_dir.join("wayland-0");
        let socket = ListeningSocket::bind_absolute(socket_path.clone())
            .map_err(|e| format!("Failed to bind isolated Wayland socket at {:?}: {:?}", socket_path, e))?;

        let socket_name = "wayland-0".to_string();

        let importer = EglDmaBufImporter::new()
            .map_err(|e| format!("Failed to initialize EglDmaBufImporter: {}", e))?;

        let x11_display = Arc::new(AtomicU32::new(u32::MAX));
        let x11_display_thread = x11_display.clone();
        let refresh_rate = Arc::new(AtomicU32::new(refresh_rate_millihertz));
        let slot = Arc::new(ParkingMutex::new(ExternalSurfaceSlot::default()));

        let panes = Arc::new(ParkingMutex::new(Vec::new()));
        let panes_thread = panes.clone();
        let surface_to_pane = Arc::new(ParkingMutex::new(std::collections::HashMap::new()));
        let surface_to_pane_thread = surface_to_pane.clone();
        let splash_or_override_surfaces =
            Arc::new(ParkingMutex::new(std::collections::HashSet::new()));
        let splash_thread = splash_or_override_surfaces.clone();
        let exit_tracker = PrimaryExitTracker::new(
            window_id.clone(),
            panes.clone(),
            surface_to_pane.clone(),
            splash_or_override_surfaces.clone(),
        );
        let exit_tracker_thread = exit_tracker.clone();
        let presentation_handoff = Arc::new(presentation_handoff::PresentationHandoff::default());
        presentation_handoff.set_policy(crate::pacing::resolve_pacing_policy());
        let presentation_handoff_thread = presentation_handoff.clone();
        let relative_acc = Arc::new(input_pipe::SharedRelativeAccumulator::new());
        let relative_acc_thread = relative_acc.clone();

        info!("[lotus-nest] nested Wayland listening on {:?} (WAYLAND_DISPLAY={})", socket_path, socket_name);

        let host_window_id = window_id.clone();
        let thread_handle = thread::Builder::new()
            .name("lotus-wayland-server".to_string())
            .spawn(move || {
                Self::run_server_loop(
                    window_id,
                    socket,
                    event_tx,
                    cmd_rx,
                    cmd_ping_source,
                    relative_acc_thread,
                    x11_display_thread,
                    output_size,
                    refresh_rate_millihertz,
                    panes_thread,
                    surface_to_pane_thread,
                    splash_thread,
                    exit_tracker_thread,
                    presentation_handoff_thread,
                );
            })
            .map_err(|e| format!("Failed to spawn Wayland server thread: {}", e))?;

        Ok(Self {
            socket_name,
            socket_path: Some(socket_path),
            runtime_dir,
            window_id: host_window_id,
            output_size,
            refresh_rate_millihertz: refresh_rate,
            x11_display,
            event_receiver: event_rx,
            command_sender: cmd_tx,
            command_ping: cmd_ping,
            relative_acc,
            importer,
            slot,
            shm_texture: None,
            panes,
            surface_to_pane,
            splash_or_override_surfaces,
            exit_tracker,
            thread_handle: Some(thread_handle),
            presentation_handoff,
            vsync_latches: std::collections::HashMap::new(),
            awaiting_present: Vec::new(),
            popup_panes: std::collections::HashMap::new(),
            surface_geometries: std::collections::HashMap::new(),
            pending_gl_cleanup: Arc::new(ParkingMutex::new((Vec::new(), Vec::new()))),
        })
    }

    pub fn input_handle(&self) -> input_pipe::WaylandInputHandle {
        input_pipe::WaylandInputHandle::new(
            self.command_sender.clone(),
            self.command_ping.clone(),
            self.relative_acc.clone(),
        )
    }

    pub fn exit_tracker(&self) -> PrimaryExitTracker {
        self.exit_tracker.clone()
    }

    fn send_command(&self, cmd: WaylandCommand) {
        let _ = self.command_sender.send(cmd);
        self.command_ping.ping();
    }

    pub fn set_pacing_policy(&self, policy: crate::pacing::PacingPolicy) {
        self.presentation_handoff.set_policy(policy);
    }

    fn run_server_loop(
        window_id: String,
        socket: ListeningSocket,
        event_sender: Sender<WaylandEvent>,
        cmd_receiver: Receiver<WaylandCommand>,
        cmd_ping_source: PingSource,
        relative_acc: Arc<input_pipe::SharedRelativeAccumulator>,
        x11_display: Arc<AtomicU32>,
        target_size: (u32, u32),
        refresh_rate_millihertz: u32,
        pane_registrations: Arc<ParkingMutex<Vec<PaneRegistration>>>,
        surface_to_pane: Arc<ParkingMutex<std::collections::HashMap<u32, String>>>,
        splash_or_override_surfaces: Arc<ParkingMutex<std::collections::HashSet<u32>>>,
        exit_tracker: PrimaryExitTracker,
        presentation_handoff: presentation_handoff::SharedPresentationHandoff,
    ) {
        // Init smithay's SHM drop thread *before* Proton/Discord exhaust the Game Mode
        // cgroup PID budget (otherwise Pool LazyLock panics and nested Xwayland dies).
        warm_smithay_shm_drop_thread();

        let mut display = Display::<LotusWaylandState>::new()
            .expect("Failed to create Wayland Display");
        let display_handle = display.handle();

        let mut state = LotusWaylandState::new(
            window_id,
            display_handle.clone(),
            event_sender.clone(),
            presentation_handoff,
            target_size,
            refresh_rate_millihertz,
            pane_registrations,
            surface_to_pane,
            splash_or_override_surfaces,
        );

        let mut event_loop: EventLoop<LotusWaylandState> = EventLoop::try_new()
            .expect("Failed to create calloop EventLoop");

        let loop_handle = event_loop.handle();
        let mut pane_listener_tokens: std::collections::HashMap<
            String,
            smithay::reexports::calloop::RegistrationToken,
        > = std::collections::HashMap::new();

        // Wake epoll immediately when the host queues a WaylandCommand.
        loop_handle
            .insert_source(cmd_ping_source, |_, _, _| {})
            .expect("Failed to insert command ping into event loop");

        // Wake epoll immediately when any Wayland client writes to the display socket.
        let display_fd = display.backend().poll_fd().as_raw_fd();
        let display_source = Generic::new(
            unsafe { smithay::reexports::calloop::generic::FdWrapper::new(display_fd) },
            Interest::READ,
            Mode::Level,
        );
        loop_handle
            .insert_source(display_source, |_event, _fd, _state| {
                Ok(smithay::reexports::calloop::PostAction::Continue)
            })
            .expect("Failed to insert Wayland display fd into event loop");

        // 1. Register incoming Wayland connection listener
        let raw_socket_fd = socket.as_raw_fd();
        let socket_source = Generic::new(
            unsafe { smithay::reexports::calloop::generic::FdWrapper::new(raw_socket_fd) },
            Interest::READ,
            Mode::Level,
        );
        loop_handle
            .insert_source(socket_source, move |_event, _fd, state| {
                if let Ok(Some(stream)) = socket.accept() {
                    debug!("[lotus-nest] accepted new client connection");
                    let _ = state.display_handle.insert_client(stream, Arc::new(server::ClientState::default()));
                    let _ = state.event_sender.send(WaylandEvent::ClientConnected);
                }
                Ok(smithay::reexports::calloop::PostAction::Continue)
            })
            .expect("Failed to insert Wayland socket into event loop");

        // 2. Launch nested Xwayland server for Proton/Wine/X11 compatibility
        let mut _xwayland_client = None;
        // smithay env_clear()s then sets WAYLAND_SOCKET. Do NOT set WAYLAND_DISPLAY=""
        // afterward — an empty value can make Xwayland ignore WAYLAND_SOCKET and attach
        // to the host/gamescope socket under XDG_RUNTIME_DIR (wrong display).
        let xwayland_log = std::fs::File::create("/tmp/lotus-nest-xwayland.log")
            .map(|f| {
                f.try_clone()
                    .map(|err| (Stdio::from(f), Stdio::from(err)))
                    .unwrap_or_else(|_| (Stdio::null(), Stdio::null()))
            })
            .unwrap_or_else(|_| (Stdio::null(), Stdio::null()));
        match XWayland::spawn(
            &display_handle,
            None,
            std::iter::empty::<(String, String)>(),
            true,
            xwayland_log.0,
            xwayland_log.1,
            |_| (),
        ) {
            Ok((xwayland, client)) => {
                let client_clone = client.clone();
                let loop_handle_clone = loop_handle.clone();
                _xwayland_client = Some(client);
                let x11_display_ev = x11_display.clone();
                let event_tx_clone = event_sender.clone();
                if let Err(e) = loop_handle.insert_source(xwayland, move |event, _, state| {
                    match event {
                        XWaylandEvent::Ready { x11_socket, display_number } => {
                            info!("[lotus-nest] nested Xwayland ready on DISPLAY=:{}", display_number);
                            x11_display_ev.store(display_number, Ordering::SeqCst);
                            let _ = event_tx_clone.send(WaylandEvent::XwaylandReady { display_number });

                            match smithay::xwayland::xwm::X11Wm::start_wm(
                                loop_handle_clone.clone(),
                                x11_socket,
                                client_clone.clone(),
                            ) {
                                Ok(wm) => {
                                    info!("[lotus-nest] attached X11 window manager to nested Xwayland");
                                    state.xwm = Some(wm);
                                }
                                Err(e) => {
                                    warn!("[lotus-nest] failed to attach X11Wm to nested Xwayland: {:?}", e);
                                }
                            }
                        }
                        XWaylandEvent::Error => {
                            warn!("[lotus-nest] Xwayland exited unexpectedly");
                        }
                    }
                }) {
                    warn!("[lotus-nest] failed to insert Xwayland source into event loop: {:?}", e);
                }
            }
            Err(e) => {
                warn!("[lotus-nest] Xwayland unavailable or failed to launch: {:?}", e);
            }
        }

        info!("[lotus-nest] Wayland event loop running");

        // Nested clients pace via host present → FrameDone only. A stalled-host
        // watchdog (below) covers gamescope suppressing exposes so Xwayland does
        // not deadlock waiting forever for wl_callback.done.
        let mut last_host_frame_done = std::time::Instant::now();
        let mut last_keep_alive_frame_done = std::time::Instant::now();
        let mut wl_carry = input_pipe::WlFixedCarry::new();
        let mut pending_frame_done_at_ns: Option<u64> = None;

        loop {
            // VRR mailbox must not inherit locked-vsync buffer pins.
            state.relax_vsync_pins_for_mailbox();
            // Coalesce absolute pointer motion across a drain batch; relative deltas
            // accumulate lock-free in `relative_acc`.
            let mut pending_motion_pane: Option<(String, f64, f64)> = None;
            let mut pending_motion_global: Option<(f64, f64)> = None;

            // Process incoming commands from the host compositor / input threads
            while let Ok(cmd) = cmd_receiver.try_recv() {
                match cmd {
                    WaylandCommand::PointerMotion { x, y } => {
                        pending_motion_global = Some((x, y));
                        continue;
                    }
                    WaylandCommand::PointerMotionForPane { pane_id, x, y } => {
                        pending_motion_pane = Some((pane_id, x, y));
                        continue;
                    }
                    other => {
                        flush_coalesced_pointer(
                            &mut state,
                            &mut pending_motion_global,
                            &mut pending_motion_pane,
                        );
                        match other {
                    // Host queues FramePresented before FrameDone on an advancing
                    // present. wayland-client runs each event as it is read, so
                    // wl_buffer.release has to be earlier in this flush than
                    // wl_callback.done or a double-buffered client starts the
                    // next frame with both buffers still busy.
                    WaylandCommand::FramePresented { surface_id, seq } => {
                        state.release_presented_buffer(surface_id, seq);
                    }
                    WaylandCommand::ReleaseRetiredHolds => {
                        state.release_retired_holds();
                    }
                    WaylandCommand::ReleaseSkipped { surface_id, seqs } => {
                        state.release_skipped_holds(surface_id, &seqs);
                    }
                    WaylandCommand::FrameDone { timestamp_ms: _ } => {
                        pending_frame_done_at_ns = None;
                        fire_frame_done(
                            &mut state,
                            &relative_acc,
                            &mut wl_carry,
                            &mut last_host_frame_done,
                        );
                    }
                    WaylandCommand::ScheduleFrameDone { release_at_ns } => {
                        let now_ns = crate::pacing::clock_monotonic_ns();
                        if release_at_ns <= now_ns {
                            pending_frame_done_at_ns = None;
                            fire_frame_done(
                                &mut state,
                                &relative_acc,
                                &mut wl_carry,
                                &mut last_host_frame_done,
                            );
                        } else {
                            pending_frame_done_at_ns = Some(release_at_ns);
                        }
                    }
                    WaylandCommand::ReleasePreviousBuffer => {
                        state.previous_dmabuf = None;
                    }
                    WaylandCommand::SetOutputRefresh { millihertz } => {
                        state.set_output_refresh(millihertz);
                    }
                    WaylandCommand::Resize { width, height } => {
                        state.target_size = (width, height);
                        if let Some(ref toplevel) = state.toplevel {
                            toplevel.with_pending_state(|s| {
                                s.size = Some((width as i32, height as i32).into());
                            });
                            toplevel.send_configure();
                        }
                    }
                    WaylandCommand::ResizePane { pane_id, width, height } => {
                        let mut should_configure = true;
                        {
                            let mut panes = state.pane_registrations.lock();
                            if let Some(p) = panes.iter_mut().find(|p| p.pane_id == pane_id) {
                                p.target_size = (width, height);
                                let mut last = p.last_configured_size.lock();
                                if *last == (width, height) {
                                    should_configure = false;
                                } else {
                                    *last = (width, height);
                                }
                            }
                        }
                        if should_configure {
                            state.reconfigure_pane_size(&pane_id, width, height);
                        }
                    }
                    WaylandCommand::SetPaneVisible { pane_id, visible } => {
                        state.set_pane_visible(&pane_id, visible);
                    }
                    WaylandCommand::SetPaneKeepAlive { pane_id, keep_alive } => {
                        state.set_pane_keep_alive(&pane_id, keep_alive);
                    }
                    WaylandCommand::SendPaneActivityHeartbeat { pane_id, x, y } => {
                        state.send_pane_activity_heartbeat(&pane_id, x, y);
                    }
                    WaylandCommand::SetHostGameMode { enabled } => {
                        if !enabled {
                            wl_carry.reset();
                            relative_acc.clear();
                        }
                        state.host_game_mode = enabled;
                        let (primary_id, overlay_ids) = {
                            let panes = state.pane_registrations.lock();
                            let primary = panes
                                .iter()
                                .find(|p| p.is_primary)
                                .map(|p| p.pane_id.clone());
                            let overlays: Vec<String> = panes
                                .iter()
                                .filter(|p| !p.is_primary)
                                .map(|p| p.pane_id.clone())
                                .collect();
                            (primary, overlays)
                        };
                        if enabled {
                            // Deactivate overlays without virtual seats so Discord emits session-bus Notify.
                            // Panes with an independent virtual wl_seat retain foreground/focus state.
                            if let Some(touch) = state.seat.get_touch() {
                                touch.cancel(&mut state);
                            }
                            for id in &overlay_ids {
                                state.set_pane_activated(id, false);
                            }
                            state.clear_keyboard_focus();
                            if let Some(ref gid) = primary_id {
                                state.set_pane_activated(gid, true);
                            }
                            state.reactivate_primary_pointer_constraints();
                        } else {
                            // Leaving game mode: clear Suspended so Chromium can paint again,
                            // and honestly unfocus/deactivate the primary game pane.
                            for id in &overlay_ids {
                                if !state.keep_alive_panes.contains(id) {
                                    state.unsuspend_pane(id);
                                }
                            }
                            state.deactivate_primary_pointer_constraints();
                            state.clear_pointer_focus();
                            state.clear_keyboard_focus();
                            if let Some(ref gid) = primary_id {
                                state.set_pane_activated(gid, false);
                            }
                            state.emit_pointer_lock(false);
                        }
                    }
                    WaylandCommand::AddPaneListener { pane_id, socket } => {
                        if let Some(old_tok) = pane_listener_tokens.remove(&pane_id) {
                            loop_handle.remove(old_tok);
                        }
                        let raw_fd = socket.as_raw_fd();
                        let socket_source = Generic::new(
                            unsafe { smithay::reexports::calloop::generic::FdWrapper::new(raw_fd) },
                            Interest::READ,
                            Mode::Level,
                        );
                        let pane_id_clone = pane_id.clone();
                        if let Ok(tok) = loop_handle.insert_source(socket_source, move |_event, _fd, state| {
                            if let Ok(Some(stream)) = socket.accept() {
                                debug!("[lotus-nest] accepted client on dedicated socket for pane '{}'", pane_id_clone);
                                let _ = state.display_handle.insert_client(
                                    stream,
                                    Arc::new(server::ClientState {
                                        compositor_state: smithay::wayland::compositor::CompositorClientState::default(),
                                        pane_id: Some(pane_id_clone.clone()),
                                    }),
                                );
                                let _ = state.event_sender.send(WaylandEvent::ClientConnected);
                            }
                            Ok(smithay::reexports::calloop::PostAction::Continue)
                        }) {
                            pane_listener_tokens.insert(pane_id, tok);
                        }
                    }
                    WaylandCommand::UnregisterPane { pane_id } => {
                        if let Some(tok) = pane_listener_tokens.remove(&pane_id) {
                            loop_handle.remove(tok);
                        }
                        state.unregister_pane(&pane_id);
                    }
                    WaylandCommand::KeyboardKey { keycode, pressed } => {
                        drain_atomic_relative(&mut state, &relative_acc, &mut wl_carry, false);
                        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                        let now_ms = monotonic_ms();
                        if let Some(keyboard) = state.seat.get_keyboard() {
                            let xkb_keycode = smithay::input::keyboard::Keycode::new(keycode);
                            let key_state = if pressed {
                                smithay::backend::input::KeyState::Pressed
                            } else {
                                smithay::backend::input::KeyState::Released
                            };
                            keyboard.input(
                                &mut state,
                                xkb_keycode,
                                key_state,
                                serial,
                                now_ms,
                                |_, _, _| smithay::input::keyboard::FilterResult::<()>::Forward,
                            );
                        }
                    }
                    WaylandCommand::PointerButtonWithDelta {
                        dx,
                        dy,
                        button,
                        pressed,
                        timestamp_ns,
                    } => {
                        if dx != 0.0 || dy != 0.0 {
                            emit_relative_delta(
                                &mut state,
                                &mut wl_carry,
                                dx,
                                dy,
                                timestamp_ns / 1_000,
                            );
                        }
                        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                        let now_ms = if timestamp_ns > 0 {
                            (timestamp_ns / 1_000_000) as u32
                        } else {
                            monotonic_ms()
                        };
                        if let Some(pointer) = state.seat.get_pointer() {
                            pointer.button(
                                &mut state,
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
                            pointer.frame(&mut state);
                        }
                    }
                    WaylandCommand::PointerButton { button, pressed } => {
                        drain_atomic_relative(&mut state, &relative_acc, &mut wl_carry, false);
                        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                        let now_ms = monotonic_ms();
                        if let Some(pointer) = state.seat.get_pointer() {
                            pointer.button(
                                &mut state,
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
                            pointer.frame(&mut state);
                        }
                    }
                    WaylandCommand::PointerButtonForPane {
                        pane_id,
                        x,
                        y,
                        button,
                        pressed,
                    } => {
                        drain_atomic_relative(&mut state, &relative_acc, &mut wl_carry, false);
                        state.dispatch_pointer_button_to_pane(&pane_id, x, y, button, pressed);
                    }
                    WaylandCommand::TouchDownForPane {
                        pane_id,
                        slot,
                        x,
                        y,
                        time_ms,
                    } => {
                        state.dispatch_touch_down_to_pane(&pane_id, slot, x, y, time_ms);
                    }
                    WaylandCommand::TouchMotionForPane {
                        pane_id,
                        slot,
                        x,
                        y,
                        time_ms,
                    } => {
                        state.dispatch_touch_motion_to_pane(&pane_id, slot, x, y, time_ms);
                    }
                    WaylandCommand::TouchUp { slot, time_ms } => {
                        state.dispatch_touch_up(slot, time_ms);
                    }
                    WaylandCommand::TouchFrame => {
                        state.dispatch_touch_frame();
                    }
                    WaylandCommand::TouchCancel => {
                        state.dispatch_touch_cancel();
                    }
                    WaylandCommand::PointerAxis {
                        horizontal,
                        vertical,
                        v120_horizontal,
                        v120_vertical,
                        wheel,
                    } => {
                        drain_atomic_relative(&mut state, &relative_acc, &mut wl_carry, false);
                        let now_ms = monotonic_ms();
                        if let Some(pointer) = state.seat.get_pointer() {
                            let source = if wheel {
                                smithay::backend::input::AxisSource::Wheel
                            } else {
                                smithay::backend::input::AxisSource::Continuous
                            };
                            let mut frame = smithay::input::pointer::AxisFrame::new(now_ms)
                                .source(source);
                            if horizontal.abs() > 0.0 {
                                frame = frame.value(
                                    smithay::backend::input::Axis::Horizontal,
                                    horizontal,
                                );
                            }
                            if vertical.abs() > 0.0 {
                                frame = frame.value(
                                    smithay::backend::input::Axis::Vertical,
                                    vertical,
                                );
                            }
                            if let Some(v) = v120_horizontal.filter(|v| *v != 0) {
                                frame = frame.v120(smithay::backend::input::Axis::Horizontal, v);
                            }
                            if let Some(v) = v120_vertical.filter(|v| *v != 0) {
                                frame = frame.v120(smithay::backend::input::Axis::Vertical, v);
                            }
                            pointer.axis(&mut state, frame);
                            pointer.frame(&mut state);
                        }
                    }
                    WaylandCommand::PointerAxisForPane {
                        pane_id,
                        x,
                        y,
                        horizontal,
                        vertical,
                        v120_horizontal,
                        v120_vertical,
                        wheel,
                    } => {
                        drain_atomic_relative(&mut state, &relative_acc, &mut wl_carry, false);
                        state.dispatch_pointer_axis_to_pane(
                            &pane_id,
                            x,
                            y,
                            horizontal,
                            vertical,
                            v120_horizontal,
                            v120_vertical,
                            wheel,
                        );
                    }
                    WaylandCommand::KeyboardKeyForPane {
                        pane_id,
                        keycode,
                        pressed,
                    } => {
                        drain_atomic_relative(&mut state, &relative_acc, &mut wl_carry, false);
                        state.dispatch_keyboard_to_pane(&pane_id, keycode, pressed);
                    }
                    WaylandCommand::TextForPane { pane_id, text } => {
                        state.dispatch_text_to_pane(&pane_id, &text);
                    }
                    WaylandCommand::SetFocusSurface { surface_id } => {
                        if let Some(surf) = state.known_surfaces.get(&surface_id) {
                            state.set_focus_surface(Some(surf.clone()));
                        }
                    }
                    WaylandCommand::FocusKeyboardPane { pane_id } => {
                        state.focus_keyboard_pane(&pane_id);
                    }
                    WaylandCommand::ClearKeyboardFocus => {
                        state.clear_keyboard_focus();
                    }
                    WaylandCommand::ClearPointerFocus => {
                        wl_carry.reset();
                        relative_acc.clear();
                        state.clear_pointer_focus();
                    }
                    WaylandCommand::ReactivatePrimaryPointerConstraints => {
                        state.reactivate_primary_pointer_constraints();
                    }
                    WaylandCommand::SetPaneActivated { pane_id, activated } => {
                        state.set_pane_activated(&pane_id, activated);
                    }
                    WaylandCommand::DismissPopupsExcept { keep_pane_id } => {
                        state.dismiss_all_grabbed_popups_except(keep_pane_id.as_deref());
                    }
                    WaylandCommand::SetClipboardImage(png_bytes) => {
                        state.set_clipboard_image(png_bytes);
                    }
                    WaylandCommand::Shutdown => {
                        info!("[lotus-nest] shutting down Wayland event loop");
                        return;
                    }
                    // Motion arms are drained above into coalesced pending.
                    WaylandCommand::PointerMotion { .. }
                    | WaylandCommand::PointerMotionForPane { .. } => unreachable!(),
                        }
                    }
                }
            }
            flush_coalesced_pointer(
                &mut state,
                &mut pending_motion_global,
                &mut pending_motion_pane,
            );
            if !relative_acc.latch_only_vsync() {
                drain_atomic_relative(&mut state, &relative_acc, &mut wl_carry, false);
            }
            if let Some(release_at_ns) = pending_frame_done_at_ns {
                if crate::pacing::clock_monotonic_ns() >= release_at_ns {
                    pending_frame_done_at_ns = None;
                    fire_frame_done(
                        &mut state,
                        &relative_acc,
                        &mut wl_carry,
                        &mut last_host_frame_done,
                    );
                }
            }

            // Dispatch incoming requests from clients and flush outgoing events
            let _ = display.dispatch_clients(&mut state);
            let _ = display.flush_clients();

            // Commits exported a sync_file while the write was still in flight.
            // calloop wakes on that fd; the host is not polled and does not block.
            for (fd, desc) in state.take_pending_acquire() {
                let fallback = desc.clone();
                let queued = std::cell::RefCell::new(Some(desc));
                let source = Generic::new(fd, Interest::READ, Mode::OneShot);
                if let Err(err) = loop_handle.insert_source(source, move |_ready, _fd, state| {
                    if let Some(queued) = queued.borrow_mut().take() {
                        let surface_id = queued.surface_id;
                        let _ = state
                            .event_sender
                            .send(WaylandEvent::FrameCommitted(queued));
                        state.wake_for_committed_frame(surface_id);
                    }
                    Ok(smithay::reexports::calloop::PostAction::Remove)
                }) {
                    warn!("[lotus-nest] acquire fence not armed ({err})");
                    let surface_id = fallback.surface_id;
                    let _ = state
                        .event_sender
                        .send(WaylandEvent::FrameCommitted(fallback));
                    state.wake_for_committed_frame(surface_id);
                }
            }

            // All real events (client sockets, Display fd, host command ping, XWayland,
            // acquire sync_file fds) wake epoll directly; timeout bounds JIT timer & watchdog.
            let refresh_mhz = state.refresh_rate_millihertz.max(1);
            let period = Duration::from_nanos(1_000_000_000_000u64 / refresh_mhz as u64);
            let stall_limit = period.saturating_mul(2).max(Duration::from_millis(32));
            let mut dispatch_timeout = stall_limit.min(Duration::from_millis(16));
            if let Some(release_at_ns) = pending_frame_done_at_ns {
                let now_ns = crate::pacing::clock_monotonic_ns();
                let rem_ns = release_at_ns.saturating_sub(now_ns);
                if rem_ns <= 250_000 {
                    // Within 0.25 ms of JIT target — fire now instead of sub-ms epoll spin.
                    pending_frame_done_at_ns = None;
                    fire_frame_done(
                        &mut state,
                        &relative_acc,
                        &mut wl_carry,
                        &mut last_host_frame_done,
                    );
                    let _ = display.flush_clients();
                } else {
                    // Ceiling to whole ms so epoll_wait never receives timeout=0 and busy-spins.
                    let rem_ms = ((rem_ns + 999_999) / 1_000_000).max(1);
                    dispatch_timeout = dispatch_timeout.min(Duration::from_millis(rem_ms));
                }
            }
            let dispatch_res = event_loop.dispatch(Some(dispatch_timeout), &mut state);
            if let Err(e) = dispatch_res {
                error!("[lotus-nest] event loop dispatch error: {:?}", e);
            }
            let _ = display.flush_clients();

            // Release JIT FrameDone as soon as its deadline lands, flushing input + callback in one write.
            if let Some(release_at_ns) = pending_frame_done_at_ns {
                if crate::pacing::clock_monotonic_ns() >= release_at_ns {
                    pending_frame_done_at_ns = None;
                    fire_frame_done(
                        &mut state,
                        &relative_acc,
                        &mut wl_carry,
                        &mut last_host_frame_done,
                    );
                    let _ = display.flush_clients();
                }
            }

            // Stalled-host watchdog only — do NOT ack frames on a free-running 8ms
            // clock (that raced nested clients to ~125Hz then stalled at 100ms+).
            if last_host_frame_done.elapsed() >= stall_limit {
                pending_frame_done_at_ns = None;
                fire_frame_done(
                    &mut state,
                    &relative_acc,
                    &mut wl_carry,
                    &mut last_host_frame_done,
                );
                // Drop the previous DMA-BUF fd so double-buffered Xwayland can recycle
                // when gamescope stops delivering host RedrawRequested.
                // Do not drop `buffer_holds` here. Those pins are the scanned-out
                // wl_buffer; releasing them on a 2-vblank stall lets the client
                // rewrite the image a spare present then samples.
                state.previous_dmabuf = None;
                let _ = display.flush_clients();
            }

            // Low-cadence (4 Hz / 250ms) wl_surface.frame callbacks for hidden keep-alive
            // panes so media pipelines & visibilitychange stay active without full-rate blit.
            if state.has_hidden_keep_alive_panes()
                && last_keep_alive_frame_done.elapsed() >= Duration::from_millis(250)
            {
                state.send_keep_alive_frame_callbacks(monotonic_ms());
                let _ = display.flush_clients();
                last_keep_alive_frame_done = std::time::Instant::now();
            }

            if exit_tracker.should_exit_after_grace(
                std::time::Instant::now(),
                Duration::from_millis(PRIMARY_EXIT_GRACE_MS),
            ) {
                exit_tracker.request_exit();
            }
        }
    }

    fn queue_client_configure(&self, pane_id: &str, width: u32, height: u32) {
        let w = width.max(32);
        let h = height.max(32);
        let skip = {
            let panes = self.panes.lock();
            panes
                .iter()
                .find(|p| p.pane_id == pane_id)
                .map(|p| *p.last_configured_size.lock() == (w, h))
                .unwrap_or(true)
        };
        if skip {
            return;
        }
        self.send_command(WaylandCommand::ResizePane {
            pane_id: pane_id.to_string(),
            width: w,
            height: h,
        });
    }

    pub fn set_external_client_size(&self, pane_id: &str, width: u32, height: u32) {
        let w = width.max(32);
        let h = height.max(32);
        {
            let mut panes = self.panes.lock();
            let Some(reg) = panes.iter_mut().find(|p| p.pane_id == pane_id) else {
                return;
            };
            if reg.is_primary || reg.follow_dock {
                warn!(
                    "[lotus-nest] set_external_client_size ignored for '{}' (primary or follow_dock)",
                    pane_id
                );
                return;
            }
            reg.configured_client_size = Some((w, h));
            reg.target_size = (w, h);
        }
        self.queue_client_configure(pane_id, w, h);
    }

    pub fn register_pane(
        &self,
        pane_id: String,
        is_primary: bool,
        follow_dock: bool,
        configured_client_size: Option<(u32, u32)>,
        dock_physical: (u32, u32),
        slot: Arc<ParkingMutex<ExternalSurfaceSlot>>,
        child_pid: Option<u32>,
        match_app_id: Option<String>,
        keep_alive: bool,
    ) -> String {
        if keep_alive {
            self.send_pane_keep_alive(&pane_id, true);
        }
        // sun_path is ~108 bytes; colons confuse Flatpak/XDG WAYLAND_DISPLAY parsers.
        // Sanitize plugin:<id>:<local> → plugin_<id>_<local> for the socket filename only.
        let socket_name = pane_wayland_socket_name(&pane_id, is_primary);
        let socket_path = self.runtime_dir.join(&socket_name);
        if !is_primary {
            let _ = std::fs::remove_file(&socket_path);
            let _ = std::fs::remove_file(format!("{}.lock", socket_path.display()));
            match ListeningSocket::bind_absolute(socket_path.clone()) {
                Ok(socket) => {
                    info!("[lotus-nest] bound dedicated socket for pane '{}' at {:?}", pane_id, socket_path);
                    self.send_command(WaylandCommand::AddPaneListener {
                        pane_id: pane_id.clone(),
                        socket,
                    });
                }
                Err(e) => {
                    warn!("[lotus-nest] failed to bind dedicated socket for pane '{}' ({:?}), using default", pane_id, e);
                }
            }
        }

        let dock_w = dock_physical.0.max(32);
        let dock_h = dock_physical.1.max(32);
        let overlay_follow = follow_dock && !is_primary;
        let effective_size = if is_primary {
            self.output_size
        } else if overlay_follow {
            (dock_w, dock_h)
        } else {
            configured_client_size.unwrap_or((dock_w, dock_h))
        };
        info!(
            "[lotus-nest] register pane '{}' primary={} follow_dock={} client_size={}x{} (dock {}x{})",
            pane_id,
            is_primary,
            overlay_follow,
            effective_size.0,
            effective_size.1,
            dock_w,
            dock_h
        );

        let mut panes = self.panes.lock();
        panes.retain(|p| p.pane_id != pane_id);
        panes.push(PaneRegistration {
            pane_id,
            is_primary,
            follow_dock: overlay_follow,
            configured_client_size: if overlay_follow {
                None
            } else {
                configured_client_size.or(Some(effective_size))
            },
            target_size: effective_size,
            last_configured_size: Arc::new(ParkingMutex::new((0, 0))),
            slot,
            child_pid,
            surface_id: Arc::new(AtomicU32::new(u32::MAX)),
            active_surface_id: Arc::new(AtomicU32::new(u32::MAX)),
            shm_texture: Arc::new(ParkingMutex::new(None)),
            match_app_id,
        });

        socket_name
    }

    pub fn queue_slot_gl_cleanup(
        &self,
        slot: &mut ExternalSurfaceSlot,
        shm_tex: Option<&mut Option<glow::Texture>>,
    ) {
        let mut q = self.pending_gl_cleanup.lock();
        if let Some(tex) = slot.current_texture.take() {
            q.0.push(tex);
        }
        if slot.current_egl_image != 0 {
            q.1.push(slot.current_egl_image);
            slot.current_egl_image = 0;
        }
        for mut popup in slot.popups.drain(..) {
            if let Some(tex) = popup.texture.take() {
                q.0.push(tex);
            }
            if popup.egl_image != 0 {
                q.1.push(popup.egl_image);
                popup.egl_image = 0;
            }
        }
        if let Some(shm) = shm_tex {
            if let Some(tex) = shm.take() {
                q.0.push(tex);
            }
        }
    }

    /// Delete any queued GL textures and EGLImageKHR handles on the render thread
    /// while the window EGL/GL context is current.
    pub fn drain_pending_gl_cleanup(&self, gl: &glow::Context) {
        let (textures, images) = {
            let mut q = self.pending_gl_cleanup.lock();
            (std::mem::take(&mut q.0), std::mem::take(&mut q.1))
        };
        if textures.is_empty() && images.is_empty() {
            return;
        }
        use glow::HasContext;
        unsafe {
            for tex in textures {
                gl.delete_texture(tex);
            }
        }
        for img in images {
            if img != 0 {
                self.importer.destroy_image(img as *mut std::ffi::c_void);
            }
        }
    }

    pub fn unregister_pane(&self, pane_id: &str) {
        let mut is_primary = false;
        let mut removed_reg = None;
        {
            let mut panes = self.panes.lock();
            is_primary = panes
                .iter()
                .any(|p| p.pane_id == pane_id && p.is_primary);
            if !is_primary {
                if let Some(idx) = panes.iter().position(|p| p.pane_id == pane_id) {
                    removed_reg = Some(panes.remove(idx));
                }
            }
        }
        if is_primary {
            return;
        }
        if let Some(reg) = removed_reg {
            let mut slot = reg.slot.lock();
            let mut shm = reg.shm_texture.lock();
            self.queue_slot_gl_cleanup(&mut slot, Some(&mut shm));
        }
        let socket_name = pane_wayland_socket_name(pane_id, false);
        let socket_path = self.runtime_dir.join(&socket_name);
        let _ = std::fs::remove_file(&socket_path);
        let _ = std::fs::remove_file(format!("{}.lock", socket_path.display()));
        if let Ok(host_runtime) = std::env::var("XDG_RUNTIME_DIR") {
            let link = PathBuf::from(host_runtime).join(&socket_name);
            let is_link = std::fs::symlink_metadata(&link)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if is_link {
                let _ = std::fs::remove_file(&link);
            }
        }
        self.send_command(WaylandCommand::UnregisterPane {
            pane_id: pane_id.to_string(),
        });
    }

    pub fn send_resize_pane(&self, pane_id: &str, width: u32, height: u32) {
        let follow = {
            let panes = self.panes.lock();
            panes
                .iter()
                .find(|p| p.pane_id == pane_id)
                .map(|p| p.follow_dock && !p.is_primary)
                .unwrap_or(false)
        };
        if !follow {
            return;
        }
        self.queue_client_configure(pane_id, width, height);
    }

    pub fn send_pane_visible(&self, pane_id: &str, visible: bool) {
        self.send_command(WaylandCommand::SetPaneVisible {
            pane_id: pane_id.to_string(),
            visible,
        });
    }

    pub fn send_pane_keep_alive(&self, pane_id: &str, keep_alive: bool) {
        self.send_command(WaylandCommand::SetPaneKeepAlive {
            pane_id: pane_id.to_string(),
            keep_alive,
        });
    }

    pub fn send_pane_activity_heartbeat(&self, pane_id: &str, x: f64, y: f64) {
        self.send_command(WaylandCommand::SendPaneActivityHeartbeat {
            pane_id: pane_id.to_string(),
            x,
            y,
        });
    }

    pub fn update_pane_pid(&self, pane_id: &str, child_pid: u32) {
        let mut panes = self.panes.lock();
        if let Some(p) = panes.iter_mut().find(|p| p.pane_id == pane_id) {
            p.child_pid = Some(child_pid);
        }
    }

    pub fn focus_pane(&self, pane_id: &str) {
        self.send_command(WaylandCommand::FocusKeyboardPane {
            pane_id: pane_id.to_string(),
        });
        self.send_command(WaylandCommand::SetPaneActivated {
            pane_id: pane_id.to_string(),
            activated: true,
        });
    }

    pub fn clear_keyboard_focus(&self) {
        self.send_command(WaylandCommand::ClearKeyboardFocus);
    }

    pub fn clear_pointer_focus(&self) {
        self.send_command(WaylandCommand::ClearPointerFocus);
    }

    pub fn reactivate_primary_pointer_constraints(&self) {
        self.send_command(WaylandCommand::ReactivatePrimaryPointerConstraints);
    }

    pub fn set_host_game_mode(&self, enabled: bool) {
        self.send_command(WaylandCommand::SetHostGameMode { enabled });
    }

    pub fn set_pane_activated(&self, pane_id: &str, activated: bool) {
        self.send_command(WaylandCommand::SetPaneActivated {
            pane_id: pane_id.to_string(),
            activated,
        });
    }

    pub fn dismiss_popups_except(&self, keep_pane_id: Option<&str>) {
        self.send_command(WaylandCommand::DismissPopupsExcept {
            keep_pane_id: keep_pane_id.map(|s| s.to_string()),
        });
    }

    pub fn focus_primary_pane(&self) -> Option<String> {
        let panes = self.panes.lock();
        if let Some(p) = panes.iter().find(|p| p.is_primary) {
            let pane_id = p.pane_id.clone();
            drop(panes);
            self.send_command(WaylandCommand::FocusKeyboardPane {
                pane_id: pane_id.clone(),
            });
            return Some(pane_id);
        }
        None
    }

    pub fn send_pointer_motion_to_pane(&self, pane_id: &str, x: f64, y: f64) {
        self.send_command(WaylandCommand::PointerMotionForPane {
            pane_id: pane_id.to_string(),
            x,
            y,
        });
    }

    pub fn send_pointer_button_to_pane(
        &self,
        pane_id: &str,
        x: f64,
        y: f64,
        button: u32,
        pressed: bool,
    ) {
        self.send_command(WaylandCommand::PointerButtonForPane {
            pane_id: pane_id.to_string(),
            x,
            y,
            button,
            pressed,
        });
    }

    pub fn send_touch_down_to_pane(
        &self,
        pane_id: &str,
        slot: u32,
        x: f64,
        y: f64,
        time_ms: u32,
    ) {
        self.send_command(WaylandCommand::TouchDownForPane {
            pane_id: pane_id.to_string(),
            slot,
            x,
            y,
            time_ms,
        });
    }

    pub fn send_touch_motion_to_pane(
        &self,
        pane_id: &str,
        slot: u32,
        x: f64,
        y: f64,
        time_ms: u32,
    ) {
        self.send_command(WaylandCommand::TouchMotionForPane {
            pane_id: pane_id.to_string(),
            slot,
            x,
            y,
            time_ms,
        });
    }

    pub fn send_touch_up(&self, slot: u32, time_ms: u32) {
        self.send_command(WaylandCommand::TouchUp { slot, time_ms });
    }

    pub fn send_touch_frame(&self) {
        self.send_command(WaylandCommand::TouchFrame);
    }

    pub fn send_touch_cancel(&self) {
        self.send_command(WaylandCommand::TouchCancel);
    }

    pub fn send_pointer_axis_to_pane(
        &self,
        pane_id: &str,
        x: f64,
        y: f64,
        horizontal: f64,
        vertical: f64,
        v120_horizontal: Option<i32>,
        v120_vertical: Option<i32>,
        wheel: bool,
    ) {
        self.send_command(WaylandCommand::PointerAxisForPane {
            pane_id: pane_id.to_string(),
            x,
            y,
            horizontal,
            vertical,
            v120_horizontal,
            v120_vertical,
            wheel,
        });
    }

    pub fn send_keyboard_to_pane(&self, pane_id: &str, keycode: u32, pressed: bool) {
        self.send_command(WaylandCommand::KeyboardKeyForPane {
            pane_id: pane_id.to_string(),
            keycode,
            pressed,
        });
    }

    pub fn send_text_to_pane(&self, pane_id: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        self.send_command(WaylandCommand::TextForPane {
            pane_id: pane_id.to_string(),
            text: text.to_string(),
        });
    }

    pub fn pump_game_frames(&mut self, gl: &glow::Context) -> bool {
        let dirty = self.pump_frames(gl);
        !dirty.is_empty()
    }

    fn vsync_fifo(&self) -> bool {
        !self
            .presentation_handoff
            .vrr_passthrough
            .load(Ordering::Acquire)
    }

    fn enqueue_vsync_frame(&mut self, surface_id: u32, seq: u64, frame: QueuedFrame) {
        if seq == 0 {
            return;
        }
        let waiting_before = self
            .vsync_latches
            .get(&surface_id)
            .map(|l| l.waiting())
            .unwrap_or(0);
        let latch = self.vsync_latches.entry(surface_id).or_default();
        if !latch.push(seq, frame) {
            debug!(
                "[lotus-nest] vsync dropped surface {surface_id} seq {seq} (not newer than the frame already accepted)"
            );
            return;
        }
        let dropped = latch.take_last_dropped();
        let waiting_after = latch.waiting();
        if !dropped.is_empty() {
            for _ in &dropped {
                self.presentation_handoff.discard_oldest(surface_id);
            }
            self.send_command(WaylandCommand::ReleaseSkipped {
                surface_id,
                seqs: dropped,
            });
        }
        if crate::nest_config::get().mem_diag && waiting_before >= 2 {
            static LAST_LATCH_LOG: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let prev = LAST_LATCH_LOG.load(std::sync::atomic::Ordering::Relaxed);
            if now.saturating_sub(prev) >= 2 {
                LAST_LATCH_LOG.store(now, std::sync::atomic::Ordering::Relaxed);
                warn!(
                    "[lotus-mem] vsync_latch surface={surface_id} \
                     waiting {waiting_before}->{waiting_after} surfaces={}",
                    self.vsync_latches.len()
                );
            }
        }
    }

    /// One new client frame per present. Empty means hold the texture already shown.
    /// Frames reach this queue only after their dma-buf write fence has signaled.
    fn promote_vsync_frames(
        &mut self,
        latest_descs: &mut std::collections::HashMap<u32, DmabufFrameDescriptor>,
        latest_shms: &mut std::collections::HashMap<u32, (u64, u32, u32, u32, Vec<u8>)>,
    ) {
        let ids: Vec<u32> = self.vsync_latches.keys().copied().collect();
        for id in ids {
            let Some(latch) = self.vsync_latches.get_mut(&id) else {
                continue;
            };
            let Some((seq, frame)) = latch.pop_next() else {
                continue;
            };
            match frame {
                QueuedFrame::Dma(mut desc) => {
                    desc.commit_seq = seq;
                    latest_descs.insert(id, desc);
                }
                QueuedFrame::Shm {
                    width,
                    height,
                    stride,
                    data,
                } => {
                    latest_shms.insert(id, (seq, width, height, stride, data));
                }
            }
        }
    }

    /// Leaving locked vsync: show the newest queued frame and drop the rest.
    fn collapse_vsync_latches(
        &mut self,
        latest_descs: &mut std::collections::HashMap<u32, DmabufFrameDescriptor>,
        latest_shms: &mut std::collections::HashMap<u32, (u64, u32, u32, u32, Vec<u8>)>,
    ) {
        if self.vsync_latches.is_empty() {
            return;
        }
        let latches = std::mem::take(&mut self.vsync_latches);
        for (id, mut latch) in latches {
            let mut last = None;
            while let Some(frame) = latch.pop_next() {
                last = Some(frame);
            }
            let Some((seq, frame)) = last else {
                continue;
            };
            match frame {
                QueuedFrame::Dma(mut desc) => {
                    desc.commit_seq = seq;
                    latest_descs.entry(id).or_insert(desc);
                }
                QueuedFrame::Shm {
                    width,
                    height,
                    stride,
                    data,
                } => {
                    latest_shms
                        .entry(id)
                        .or_insert((seq, width, height, stride, data));
                }
            }
        }
    }

    fn note_vsync_frame(&mut self, surface_id: u32, seq: u64) {
        if seq > 0 {
            self.awaiting_present.push((surface_id, seq));
        }
    }

    /// True when at least one newly-popped client frame is awaiting a real swap.
    pub fn has_frames_awaiting_present(&self) -> bool {
        !self.awaiting_present.is_empty()
    }

    /// Seqs whose textures were imported. The caller sends these after a real swap.
    pub fn take_frames_awaiting_present(&mut self) -> Vec<(u32, u64)> {
        std::mem::take(&mut self.awaiting_present)
    }

    /// Put seqs back when the retire fence has not signaled, ahead of anything
    /// imported by a later pump, so the next present retries the release.
    pub fn restore_frames_awaiting_present(&mut self, mut frames: Vec<(u32, u64)>) {
        if frames.is_empty() {
            return;
        }
        frames.append(&mut self.awaiting_present);
        self.awaiting_present = frames;
    }

    pub fn note_frame_presented(&self, surface_id: u32, seq: u64) {
        if seq == 0 {
            return;
        }
        self.send_command(WaylandCommand::FramePresented { surface_id, seq });
    }

    /// True when a newer client frame is queued behind the one just imported.
    pub fn vsync_frames_waiting(&self) -> bool {
        self.vsync_latches.values().any(|latch| latch.waiting() > 0)
    }

    pub fn pump_frames(&mut self, gl: &glow::Context) -> Vec<String> {
        self.drain_pending_gl_cleanup(gl);
        let mut dirty_panes = Vec::new();
        let fifo = self.vsync_fifo();
        // Mailbox keeps only the latest buffer per surface. Locked vsync queues
        // every commit and imports one per present so a late frame holds instead
        // of scanning an older buffer back out.
        let mut latest_descs: std::collections::HashMap<u32, DmabufFrameDescriptor> =
            std::collections::HashMap::new();
        let mut latest_shms: std::collections::HashMap<u32, (u64, u32, u32, u32, Vec<u8>)> =
            std::collections::HashMap::new();
        // Track which panes got a *presented* texture this pump (for stats once each).
        let mut presented_slots: Vec<(String, bool, Arc<ParkingMutex<ExternalSurfaceSlot>>)> =
            Vec::new();

        if !fifo {
            self.collapse_vsync_latches(&mut latest_descs, &mut latest_shms);
        }

        while let Ok(event) = self.event_receiver.try_recv() {
            match event {
                WaylandEvent::FrameCommitted(desc) => {
                    if fifo && desc.commit_seq > 0 {
                        let surface_id = desc.surface_id;
                        let seq = desc.commit_seq;
                        self.enqueue_vsync_frame(surface_id, seq, QueuedFrame::Dma(desc));
                    } else {
                        latest_descs.insert(desc.surface_id, desc);
                    }
                }
                WaylandEvent::ShmFrameCommitted {
                    surface_id,
                    commit_seq,
                    width,
                    height,
                    stride,
                    data,
                } => {
                    if fifo && commit_seq > 0 {
                        self.enqueue_vsync_frame(
                            surface_id,
                            commit_seq,
                            QueuedFrame::Shm {
                                width,
                                height,
                                stride,
                                data,
                            },
                        );
                    } else {
                        latest_shms.insert(surface_id, (commit_seq, width, height, stride, data));
                    }
                }
                WaylandEvent::XwaylandReady { display_number } => {
                    debug!("[lotus-nest] host notified Xwayland DISPLAY=:{}", display_number);
                }
                WaylandEvent::ClientConnected => {
                    debug!("[lotus-nest] client connected to nested sub-compositor");
                }
                WaylandEvent::ClientDisconnected => {
                    debug!("[lotus-nest] client disconnected from nested sub-compositor");
                    if self.exit_tracker.primary_ever_presented()
                        && self.exit_tracker.count_managed_primary_surfaces() == 0
                    {
                        if let Some(primary_id) = self.exit_tracker.primary_pane_id() {
                            self.exit_tracker.on_surface_closed(&primary_id, u32::MAX);
                        }
                    }
                }
                WaylandEvent::SurfaceConfigured { .. } => {}
                WaylandEvent::SurfaceGeometry { surface_id, geometry } => {
                    self.surface_geometries.insert(surface_id, geometry);
                }
                WaylandEvent::WindowCreated { pane_id, surface_id, title, app_id: _, role, width, height } => {
                    debug!("[lotus-nest] window created on pane '{}': id={}, role={}, title={:?}, {}x{}", pane_id, surface_id, role, title, width, height);
                }
                WaylandEvent::WindowUpdated { pane_id, surface_id, title, app_id: _, width: _, height: _ } => {
                    debug!("[lotus-nest] window updated on pane '{}': id={}, title={:?}", pane_id, surface_id, title);
                }
                WaylandEvent::WindowClosed { pane_id, surface_id } => {
                    debug!("[lotus-nest] window closed on pane '{}': id={}", pane_id, surface_id);
                    self.exit_tracker.on_surface_closed(&pane_id, surface_id);
                    self.vsync_latches.remove(&surface_id);
                    self.surface_geometries.remove(&surface_id);
                    self.popup_panes.retain(|_, pid| pid != &pane_id);
                }
                WaylandEvent::PopupConfigured {
                    pane_id,
                    surface_id,
                    x,
                    y,
                    width,
                    height,
                } => {
                    self.popup_panes.insert(surface_id, pane_id.clone());
                    let slot_arc = {
                        let panes = self.panes.lock();
                        panes
                            .iter()
                            .find(|p| p.pane_id == pane_id)
                            .map(|p| p.slot.clone())
                    };
                    if let Some(slot_arc) = slot_arc {
                        let mut guard = slot_arc.lock();
                        if let Some(p) = guard.popups.iter_mut().find(|p| p.surface_id == surface_id) {
                            p.x = x;
                            p.y = y;
                            if p.width == 0 && width > 0 {
                                p.width = width;
                            }
                            if p.height == 0 && height > 0 {
                                p.height = height;
                            }
                            if p.texture.is_some() && !dirty_panes.contains(&pane_id) {
                                dirty_panes.push(pane_id.clone());
                            }
                        } else {
                            guard.popups.push(ExternalPopupSlot {
                                surface_id,
                                x,
                                y,
                                texture: None,
                                egl_image: 0,
                                target: glow::TEXTURE_2D,
                                is_external_oes: false,
                                width,
                                height,
                                y_inverted: false,
                            });
                        }
                    }
                }
                WaylandEvent::PopupUnmapped { pane_id, surface_id } => {
                    latest_descs.remove(&surface_id);
                    latest_shms.remove(&surface_id);
                    self.vsync_latches.remove(&surface_id);
                    let slot_arc = {
                        let panes = self.panes.lock();
                        panes
                            .iter()
                            .find(|p| p.pane_id == pane_id)
                            .map(|p| p.slot.clone())
                    };
                    if let Some(slot_arc) = slot_arc {
                        let released = {
                            let mut guard = slot_arc.lock();
                            guard
                                .popups
                                .iter_mut()
                                .find(|p| p.surface_id == surface_id)
                                .map(|p| {
                                    let tex = p.texture.take();
                                    let img = std::mem::replace(&mut p.egl_image, 0);
                                    (tex, img)
                                })
                        };
                        if let Some((old_tex, old_img)) = released {
                            unsafe {
                                use glow::HasContext;
                                if let Some(tex) = old_tex {
                                    gl.delete_texture(tex);
                                }
                            }
                            if old_img != 0 {
                                self.importer
                                    .destroy_image(old_img as *mut std::ffi::c_void);
                            }
                            if !dirty_panes.contains(&pane_id) {
                                dirty_panes.push(pane_id);
                            }
                        }
                    }
                }
                WaylandEvent::PopupDestroyed { pane_id, surface_id } => {
                    self.popup_panes.remove(&surface_id);
                    latest_descs.remove(&surface_id);
                    latest_shms.remove(&surface_id);
                    self.vsync_latches.remove(&surface_id);
                    let slot_arc = {
                        let panes = self.panes.lock();
                        panes
                            .iter()
                            .find(|p| p.pane_id == pane_id)
                            .map(|p| p.slot.clone())
                    };
                    if let Some(slot_arc) = slot_arc {
                        let removed = {
                            let mut guard = slot_arc.lock();
                            if let Some(pos) = guard
                                .popups
                                .iter()
                                .position(|p| p.surface_id == surface_id)
                            {
                                let p = guard.popups.remove(pos);
                                Some((p.texture, p.egl_image))
                            } else {
                                None
                            }
                        };
                        if let Some((old_tex, old_img)) = removed {
                            unsafe {
                                use glow::HasContext;
                                if let Some(tex) = old_tex {
                                    gl.delete_texture(tex);
                                }
                            }
                            if old_img != 0 {
                                self.importer
                                    .destroy_image(old_img as *mut std::ffi::c_void);
                            }
                            if !dirty_panes.contains(&pane_id) {
                                dirty_panes.push(pane_id);
                            }
                        }
                    }
                }
                WaylandEvent::CursorChanged(_) => {
                    // Applied immediately via EngineCommand::NestedCursor; ignore here.
                }
            }
        }

        if fifo {
            self.promote_vsync_frames(&mut latest_descs, &mut latest_shms);
        }

        let refresh_mhz = self.refresh_rate_millihertz.load(Ordering::SeqCst).max(1);
        let refresh_hz = refresh_mhz as f32 / 1000.0;
        let min_ft_ms = 1000.0 / refresh_hz.max(1.0);

        for (_surface_id, desc) in latest_descs {
            let surface_id = desc.surface_id;
            let commit_seq = desc.commit_seq;
            let mut latched_feedback = false;
            match self.importer.import_texture(gl, &desc) {
                Ok(imported) => {
                    let mut applied = false;
                    if let Some(popup_pane_id) = self.popup_panes.get(&surface_id).cloned() {
                        let slot_arc = {
                            let panes = self.panes.lock();
                            panes
                                .iter()
                                .find(|p| p.pane_id == popup_pane_id)
                                .map(|p| p.slot.clone())
                        };
                        if let Some(slot_arc) = slot_arc {
                            let image_bits = imported.egl_image as usize;
                            let (old_tex, old_image) = {
                                let mut guard = slot_arc.lock();
                                if let Some(p) =
                                    guard.popups.iter_mut().find(|p| p.surface_id == surface_id)
                                {
                                    let old_tex = p.texture.take();
                                    let old_image = std::mem::replace(&mut p.egl_image, image_bits);
                                    p.texture = Some(imported.texture);
                                    p.target = imported.target;
                                    p.is_external_oes = imported.is_external_oes;
                                    p.width = imported.width;
                                    p.height = imported.height;
                                    p.y_inverted = imported.y_inverted;
                                    (old_tex, old_image)
                                } else {
                                    guard.popups.push(ExternalPopupSlot {
                                        surface_id,
                                        x: 0,
                                        y: 0,
                                        texture: Some(imported.texture),
                                        egl_image: image_bits,
                                        target: imported.target,
                                        is_external_oes: imported.is_external_oes,
                                        width: imported.width,
                                        height: imported.height,
                                        y_inverted: imported.y_inverted,
                                    });
                                    (None, 0)
                                }
                            };
                            unsafe {
                                use glow::HasContext;
                                if let Some(tex) = old_tex {
                                    gl.delete_texture(tex);
                                }
                            }
                            if old_image != 0 {
                                self.importer
                                    .destroy_image(old_image as *mut std::ffi::c_void);
                            }
                            if !dirty_panes.contains(&popup_pane_id) {
                                dirty_panes.push(popup_pane_id);
                            }
                            self.note_vsync_frame(surface_id, commit_seq);
                            self.presentation_handoff.latch_surface(surface_id);
                            latched_feedback = true;
                            applied = true;
                        }
                    } else {
                        let pane_info = {
                            let s2p = self.surface_to_pane.lock();
                            let panes = self.panes.lock();
                            if let Some(p_id) = s2p.get(&surface_id).cloned() {
                                panes.iter().find(|p| p.pane_id == p_id).map(|p| {
                                    (
                                        p.pane_id.clone(),
                                        p.is_primary,
                                        p.slot.clone(),
                                        p.active_surface_id.clone(),
                                    )
                                })
                            } else {
                                None
                            }
                        };

                        if let Some((pane_id, is_primary, slot, active_sid)) = pane_info {
                        let is_splash_or_or = self
                            .splash_or_override_surfaces
                            .lock()
                            .contains(&surface_id);
                        let mut apply = true;
                        if is_primary {
                            let active = active_sid.load(Ordering::SeqCst);
                            let active_is_managed = active != u32::MAX
                                && !self.splash_or_override_surfaces.lock().contains(&active);
                            if is_splash_or_or {
                                if active_is_managed {
                                    apply = false;
                                }
                            } else {
                                let px = imported.width.saturating_mul(imported.height);
                                let tiny = imported.width <= 64 && imported.height <= 64;
                                if tiny && active_is_managed && active != surface_id {
                                    apply = false;
                                } else if !tiny && (!active_is_managed || active != surface_id) {
                                    let cur = slot.lock();
                                    let cur_px = cur.width.saturating_mul(cur.height);
                                    drop(cur);
                                    if !active_is_managed || px >= cur_px {
                                        active_sid.store(surface_id, Ordering::SeqCst);
                                    } else {
                                        apply = false;
                                    }
                                }
                            }
                        } else if !should_apply_non_primary_frame(&active_sid, surface_id) {
                            apply = false;
                        }

                        if apply {
                            let center = (is_primary && is_splash_or_or).then_some(self.output_size);
                            // Drop the previous DMA import once — pane slot and the
                            // primary default slot share the same GL texture name.
                            let image_bits = imported.egl_image as usize;
                            let (old_tex, old_image) = {
                                let mut guard = slot.lock();
                                let old_tex = guard.current_texture.take();
                                let old_image = guard.current_egl_image;
                                guard.current_egl_image = image_bits;
                                guard.current_texture = Some(imported.texture);
                                guard.target = imported.target;
                                guard.is_external_oes = imported.is_external_oes;
                                guard.width = imported.width;
                                guard.height = imported.height;
                                guard.y_inverted = imported.y_inverted;
                                guard.center_in_output = center;
                                guard.window_geometry =
                                    self.surface_geometries.get(&surface_id).copied().flatten();
                                (old_tex, old_image)
                            };

                            if is_primary {
                                let mut def_guard = self.slot.lock();
                                def_guard.current_texture = Some(imported.texture);
                                def_guard.current_egl_image = image_bits;
                                def_guard.target = imported.target;
                                def_guard.is_external_oes = imported.is_external_oes;
                                def_guard.width = imported.width;
                                def_guard.height = imported.height;
                                def_guard.y_inverted = imported.y_inverted;
                                def_guard.center_in_output = center;
                                def_guard.window_geometry =
                                    self.surface_geometries.get(&surface_id).copied().flatten();
                                if !is_splash_or_or && imported.width > 64 && imported.height > 64 {
                                    self.exit_tracker.note_primary_presented();
                                }
                            }

                            if old_image != 0 {
                                unsafe {
                                    use glow::HasContext;
                                    if let Some(tex) = old_tex {
                                        gl.delete_texture(tex);
                                    }
                                }
                                self.importer
                                    .destroy_image(old_image as *mut std::ffi::c_void);
                            }

                            if !dirty_panes.contains(&pane_id) {
                                dirty_panes.push(pane_id.clone());
                                presented_slots.push((pane_id, is_primary, slot.clone()));
                            }
                            self.note_vsync_frame(surface_id, commit_seq);
                            self.presentation_handoff.latch_surface(surface_id);
                            latched_feedback = true;
                            applied = true;
                        }
                    }
                    }
                    if !applied {
                        unsafe {
                            use glow::HasContext;
                            gl.delete_texture(imported.texture);
                        }
                        self.importer.destroy_image(imported.egl_image);
                    }
                }
                Err(e) => {
                    error!("[lotus-nest] failed to import DMA-BUF for surface {}: {}", surface_id, e);
                    self.release_previous_buffer();
                }
            }
            if commit_seq > 0 && !latched_feedback {
                self.presentation_handoff.discard_oldest(surface_id);
            }
        }

        for (surface_id, (commit_seq, width, height, stride, data)) in latest_shms {
            let popup_pane_id = self.popup_panes.get(&surface_id).cloned();
            // Pointer images are ≤128px. A cursor commit that raced set_cursor
            // must not replace the pane texture (it would scale to the window).
            // Never drop registered xdg_popup buffers here (tooltips/menus can be small).
            if popup_pane_id.is_none() && width > 0 && height > 0 && width <= 128 && height <= 128 {
                if commit_seq > 0 {
                    self.presentation_handoff.discard_oldest(surface_id);
                }
                continue;
            }
            if let Some(pane_id) = popup_pane_id {
                let mut latched_feedback = false;
                let slot_arc = {
                    let panes = self.panes.lock();
                    panes
                        .iter()
                        .find(|p| p.pane_id == pane_id)
                        .map(|p| p.slot.clone())
                };
                if let Some(slot_arc) = slot_arc {
                    let (tex_to_reuse, old_image) = {
                        let mut guard = slot_arc.lock();
                        if let Some(p) =
                            guard.popups.iter_mut().find(|p| p.surface_id == surface_id)
                        {
                            if p.egl_image != 0 {
                                let img = std::mem::replace(&mut p.egl_image, 0);
                                (p.texture.take(), img)
                            } else {
                                (p.texture, 0)
                            }
                        } else {
                            (None, 0)
                        }
                    };
                    if old_image != 0 {
                        unsafe {
                            use glow::HasContext;
                            if let Some(old_tex) = tex_to_reuse {
                                gl.delete_texture(old_tex);
                            }
                        }
                        self.importer
                            .destroy_image(old_image as *mut std::ffi::c_void);
                    }
                    let tex = unsafe {
                        use glow::HasContext;
                        let tex = if old_image == 0 {
                            tex_to_reuse
                        } else {
                            None
                        }
                        .unwrap_or_else(|| {
                            let t = gl.create_texture().expect("Failed to create popup SHM GL texture");
                            gl.bind_texture(glow::TEXTURE_2D, Some(t));
                            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
                            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
                            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
                            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
                            t
                        });
                        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                        let row_len = if stride > 0 && stride != width * 4 && stride % 4 == 0 {
                            (stride / 4) as i32
                        } else {
                            0
                        };
                        if row_len != 0 {
                            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, row_len);
                        }
                        gl.tex_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            glow::RGBA as i32,
                            width as i32,
                            height as i32,
                            0,
                            glow::BGRA,
                            glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(Some(&data)),
                        );
                        if row_len != 0 {
                            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
                        }
                        gl.bind_texture(glow::TEXTURE_2D, None);
                        tex
                    };
                    {
                        let mut guard = slot_arc.lock();
                        if let Some(p) =
                            guard.popups.iter_mut().find(|p| p.surface_id == surface_id)
                        {
                            p.texture = Some(tex);
                            p.egl_image = 0;
                            p.target = glow::TEXTURE_2D;
                            p.is_external_oes = false;
                            p.width = width;
                            p.height = height;
                            p.y_inverted = false;
                        } else {
                            guard.popups.push(ExternalPopupSlot {
                                surface_id,
                                x: 0,
                                y: 0,
                                texture: Some(tex),
                                egl_image: 0,
                                target: glow::TEXTURE_2D,
                                is_external_oes: false,
                                width,
                                height,
                                y_inverted: false,
                            });
                        }
                    }
                    if !dirty_panes.contains(&pane_id) {
                        dirty_panes.push(pane_id);
                    }
                    self.note_vsync_frame(surface_id, commit_seq);
                    self.presentation_handoff.latch_surface(surface_id);
                    latched_feedback = true;
                }
                if commit_seq > 0 && !latched_feedback {
                    self.presentation_handoff.discard_oldest(surface_id);
                }
                continue;
            }
            let mut latched_feedback = false;
            let pane_info = {
                let s2p = self.surface_to_pane.lock();
                let panes = self.panes.lock();
                if let Some(p_id) = s2p.get(&surface_id).cloned() {
                    panes.iter().find(|p| p.pane_id == p_id).map(|p| {
                        (
                            p.pane_id.clone(),
                            p.is_primary,
                            p.slot.clone(),
                            p.shm_texture.clone(),
                            p.active_surface_id.clone(),
                        )
                    })
                } else {
                    None
                }
            };

            if let Some((pane_id, is_primary, slot, shm_tex_arc, active_sid)) = pane_info {
                let is_splash_or_or = self
                    .splash_or_override_surfaces
                    .lock()
                    .contains(&surface_id);
                let mut apply = true;
                if is_primary {
                    let active = active_sid.load(Ordering::SeqCst);
                    let active_is_managed = active != u32::MAX
                        && !self.splash_or_override_surfaces.lock().contains(&active);
                    if is_splash_or_or {
                        if active_is_managed {
                            apply = false;
                        }
                    } else {
                        let px = width.saturating_mul(height);
                        let tiny = width <= 64 && height <= 64;
                        if tiny && active_is_managed && active != surface_id {
                            apply = false;
                        } else if !tiny && (!active_is_managed || active != surface_id) {
                            let cur = slot.lock();
                            let cur_px = cur.width.saturating_mul(cur.height);
                            drop(cur);
                            if !active_is_managed || px >= cur_px {
                                active_sid.store(surface_id, Ordering::SeqCst);
                            } else {
                                apply = false;
                            }
                        }
                    }
                } else if !should_apply_non_primary_frame(&active_sid, surface_id) {
                    apply = false;
                }
                if !apply {
                    if commit_seq > 0 {
                        self.presentation_handoff.discard_oldest(surface_id);
                    }
                    continue;
                }
                let center = (is_primary && is_splash_or_or).then_some(self.output_size);
                unsafe {
                    use glow::HasContext;
                    let mut tex_guard = shm_tex_arc.lock();
                    let tex = *tex_guard.get_or_insert_with(|| {
                        let t = gl.create_texture().expect("Failed to create SHM GL texture");
                        gl.bind_texture(glow::TEXTURE_2D, Some(t));
                        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
                        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
                        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
                        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
                        t
                    });

                    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    let row_len = if stride > 0 && stride != width * 4 && stride % 4 == 0 {
                        (stride / 4) as i32
                    } else {
                        0
                    };
                    if row_len != 0 {
                        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, row_len);
                    }
                    gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::RGBA as i32,
                        width as i32,
                        height as i32,
                        0,
                        glow::BGRA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(&data)),
                    );
                    if row_len != 0 {
                        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
                    }
                    gl.bind_texture(glow::TEXTURE_2D, None);
                    drop(tex_guard);

                    let (old_dma_tex, old_dma_image) = {
                        let mut guard = slot.lock();
                        let prev = if guard.current_egl_image != 0 {
                            (
                                guard.current_texture.take(),
                                std::mem::replace(&mut guard.current_egl_image, 0),
                            )
                        } else {
                            (None, 0)
                        };
                        guard.current_texture = Some(tex);
                        guard.target = glow::TEXTURE_2D;
                        guard.is_external_oes = false;
                        guard.width = width;
                        guard.height = height;
                        // wl_shm is top-down. glTexImage2D stores row0 at the GL
                        // bottom, so the compositor must flip V (y_inverted=false →
                        // flip_y=1). Hardcoding true left weston-terminal upside-down.
                        guard.y_inverted = false;
                        guard.center_in_output = center;
                        guard.window_geometry =
                            self.surface_geometries.get(&surface_id).copied().flatten();
                        prev
                    };

                    if is_primary {
                        let mut def_guard = self.slot.lock();
                        def_guard.current_texture = Some(tex);
                        def_guard.current_egl_image = 0;
                        def_guard.target = glow::TEXTURE_2D;
                        def_guard.is_external_oes = false;
                        def_guard.width = width;
                        def_guard.height = height;
                        def_guard.y_inverted = false;
                        def_guard.center_in_output = center;
                        def_guard.window_geometry =
                            self.surface_geometries.get(&surface_id).copied().flatten();
                        if !is_splash_or_or && width > 64 && height > 64 {
                            self.exit_tracker.note_primary_presented();
                        }
                    }

                    if old_dma_image != 0 {
                        if let Some(old_tex) = old_dma_tex {
                            gl.delete_texture(old_tex);
                        }
                        self.importer
                            .destroy_image(old_dma_image as *mut std::ffi::c_void);
                    }

                    if !dirty_panes.contains(&pane_id) {
                        dirty_panes.push(pane_id.clone());
                        presented_slots.push((pane_id, is_primary, slot.clone()));
                    }
                    self.note_vsync_frame(surface_id, commit_seq);
                    self.presentation_handoff.latch_surface(surface_id);
                    latched_feedback = true;
                }
            }
            if commit_seq > 0 && !latched_feedback {
                self.presentation_handoff.discard_oldest(surface_id);
            }
        }

        // Ingest FPS — commit interval (matches Steam overlay cadence).
        let now = std::time::Instant::now();
        for (_pane_id, is_primary, slot) in presented_slots {
            let mut guard = slot.lock();
            guard.frame_counter = guard.frame_counter.wrapping_add(1);
            guard.commit_counter = guard.commit_counter.wrapping_add(1);
            guard.ingest_since_present = guard.ingest_since_present.saturating_add(1);
            let ingest_ms = if let Some(last) = guard.last_ingest_instant {
                now.duration_since(last).as_secs_f32() * 1000.0
            } else {
                min_ft_ms
            };
            let ingest_ms = ingest_ms.max(min_ft_ms * 0.5);
            guard.last_ingest_instant = Some(now);
            let instant_ingest_fps = (1000.0 / ingest_ms).min(refresh_hz * 1.05);
            if guard.ingest_fps == 0.0 {
                guard.ingest_fps = instant_ingest_fps;
            } else {
                guard.ingest_fps = guard.ingest_fps * 0.85 + instant_ingest_fps * 0.15;
            }
            guard.rolling_ingest_ms.push(ingest_ms);
            if guard.rolling_ingest_ms.len() > 60 {
                guard.rolling_ingest_ms.remove(0);
            }
            guard.stats_updated = true;
            if is_primary {
                let mut def_guard = self.slot.lock();
                def_guard.frame_counter = guard.frame_counter;
                def_guard.commit_counter = guard.commit_counter;
                def_guard.ingest_fps = guard.ingest_fps;
                def_guard.stats_updated = true;
            }
        }

        // FrameDone + buffer release happen AFTER the host swap (app.rs), not here.
        // Acking before present free-runs the game against a late scanout clock.

        if self.exit_tracker.should_exit_after_grace(
            std::time::Instant::now(),
            Duration::from_millis(PRIMARY_EXIT_GRACE_MS),
        ) {
            self.exit_tracker.request_exit();
        }

        dirty_panes
    }

    /// Forward a keyboard key event to the sub-compositor.
    pub fn send_key(&self, keycode: u32, pressed: bool) {
        self.send_command(WaylandCommand::KeyboardKey { keycode, pressed });
    }

    /// Forward a pointer motion event to the sub-compositor.
    pub fn send_pointer_motion(&self, x: f64, y: f64) {
        self.send_command(WaylandCommand::PointerMotion { x, y });
    }

    /// Accumulate relative pointer deltas without locking `LotusWaylandServer` where possible.
    pub fn push_relative_motion(&self, dx: f64, dy: f64, now_ns: u64) {
        let sens = input_pipe::mouse_sensitivity();
        self.relative_acc.push_delta(dx * sens, dy * sens, now_ns);
        if !self.relative_acc.latch_only_vsync() {
            self.command_ping.ping();
        }
    }

    /// Forward a pointer button event to the sub-compositor.
    pub fn send_pointer_button(&self, button: u32, pressed: bool) {
        self.send_command(WaylandCommand::PointerButton { button, pressed });
    }

    /// Forward a pointer scroll/axis event to the sub-compositor.
    pub fn send_pointer_axis(
        &self,
        horizontal: f64,
        vertical: f64,
        v120_horizontal: Option<i32>,
        v120_vertical: Option<i32>,
        wheel: bool,
    ) {
        self.send_command(WaylandCommand::PointerAxis {
            horizontal,
            vertical,
            v120_horizontal,
            v120_vertical,
            wheel,
        });
    }

    /// Resize the sub-compositor's target window geometry.
    pub fn send_resize(&self, width: u32, height: u32) {
        self.send_command(WaylandCommand::Resize { width, height });
    }

    /// Notify client frame callbacks immediately that a frame has presented to the screen.
    pub fn notify_frame_done(&self, timestamp_ms: u32) {
        self.send_command(WaylandCommand::FrameDone { timestamp_ms });
    }

    /// Schedule JIT `FrameDone` release at `release_at_ns` (`CLOCK_MONOTONIC`).
    pub fn schedule_frame_done(&self, release_at_ns: u64) {
        self.send_command(WaylandCommand::ScheduleFrameDone { release_at_ns });
    }

    /// Free pins older than the scanned-out frame. Queued before FrameDone so
    /// a missed flip still leaves the client one buffer to draw into.
    pub fn release_retired_holds(&self) {
        self.send_command(WaylandCommand::ReleaseRetiredHolds);
    }

    /// Keep nested `wl_output` refresh rate matched to the host monitor.
    pub fn set_output_refresh(&self, millihertz: u32) {
        let millihertz = millihertz.max(1);
        let prev = self.refresh_rate_millihertz.swap(millihertz, Ordering::SeqCst);
        if prev != millihertz {
            self.send_command(WaylandCommand::SetOutputRefresh { millihertz });
        }
    }

    /// Release previous buffer reference so client can reuse the swapchain image.
    pub fn release_previous_buffer(&self) {
        self.send_command(WaylandCommand::ReleasePreviousBuffer);
    }

    /// Publish PNG bytes onto the nested Wayland clipboard (`image/png`).
    pub fn set_clipboard_image(&self, png_bytes: Vec<u8>) {
        self.send_command(WaylandCommand::SetClipboardImage(png_bytes));
    }

    /// Get active X11 display number if nested Xwayland is running.
    pub fn get_x11_display(&self) -> Option<u32> {
        let d = self.x11_display.load(Ordering::SeqCst);
        if d != u32::MAX { Some(d) } else { None }
    }

}

/// Create+drop a tiny SHM pool so smithay's drop-thread LazyLock initializes while
/// we still have headroom to spawn threads (before Proton/Discord).
fn warm_smithay_shm_drop_thread() {
    use std::io::Write;
    use std::num::NonZeroUsize;
    use std::os::fd::OwnedFd;

    let path = std::env::temp_dir().join(format!(
        "lotus-nest-shm-warm-{}",
        std::process::id()
    ));
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) => {
            warn!("[lotus-nest] shm warm: open failed: {e}");
            return;
        }
    };
    let _ = file.write_all(&[0u8; 4096]);
    let _ = std::fs::remove_file(&path);
    let fd = OwnedFd::from(file);
    let size = NonZeroUsize::new(4096).unwrap();
    match smithay::wayland::shm::pool::Pool::new(fd, size) {
        Ok(pool) => {
            drop(pool);
            info!("[lotus-nest] warmed smithay SHM drop thread before nesting clients");
        }
        Err(_) => {
            warn!("[lotus-nest] shm warm: Pool::new failed");
        }
    }
}

impl LotusWaylandServer {
    /// Wait up to `timeout` for nested Xwayland to initialize and announce its display number.
    pub fn wait_for_x11_ready(&self, timeout: Duration) -> Option<u32> {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            let d = self.x11_display.load(Ordering::SeqCst);
            if d != u32::MAX {
                return Some(d);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }
}

/// Map winit `KeyCode` to Linux evdev scancode for Wayland keyboard forwarding.
pub fn winit_key_to_evdev(key: winit::keyboard::KeyCode) -> u32 {
    use winit::keyboard::KeyCode;
    match key {
        KeyCode::Escape => 1,
        KeyCode::Digit1 => 2,
        KeyCode::Digit2 => 3,
        KeyCode::Digit3 => 4,
        KeyCode::Digit4 => 5,
        KeyCode::Digit5 => 6,
        KeyCode::Digit6 => 7,
        KeyCode::Digit7 => 8,
        KeyCode::Digit8 => 9,
        KeyCode::Digit9 => 10,
        KeyCode::Digit0 => 11,
        KeyCode::Minus => 12,
        KeyCode::Equal => 13,
        KeyCode::Backspace => 14,
        KeyCode::Tab => 15,
        KeyCode::KeyQ => 16,
        KeyCode::KeyW => 17,
        KeyCode::KeyE => 18,
        KeyCode::KeyR => 19,
        KeyCode::KeyT => 20,
        KeyCode::KeyY => 21,
        KeyCode::KeyU => 22,
        KeyCode::KeyI => 23,
        KeyCode::KeyO => 24,
        KeyCode::KeyP => 25,
        KeyCode::BracketLeft => 26,
        KeyCode::BracketRight => 27,
        KeyCode::Enter => 28,
        KeyCode::ControlLeft => 29,
        KeyCode::KeyA => 30,
        KeyCode::KeyS => 31,
        KeyCode::KeyD => 32,
        KeyCode::KeyF => 33,
        KeyCode::KeyG => 34,
        KeyCode::KeyH => 35,
        KeyCode::KeyJ => 36,
        KeyCode::KeyK => 37,
        KeyCode::KeyL => 38,
        KeyCode::Semicolon => 39,
        KeyCode::Quote => 40,
        KeyCode::Backquote => 41,
        KeyCode::ShiftLeft => 42,
        KeyCode::Backslash => 43,
        KeyCode::KeyZ => 44,
        KeyCode::KeyX => 45,
        KeyCode::KeyC => 46,
        KeyCode::KeyV => 47,
        KeyCode::KeyB => 48,
        KeyCode::KeyN => 49,
        KeyCode::KeyM => 50,
        KeyCode::Comma => 51,
        KeyCode::Period => 52,
        KeyCode::Slash => 53,
        KeyCode::ShiftRight => 54,
        KeyCode::NumpadMultiply => 55,
        KeyCode::AltLeft => 56,
        KeyCode::Space => 57,
        KeyCode::CapsLock => 58,
        KeyCode::F1 => 59,
        KeyCode::F2 => 60,
        KeyCode::F3 => 61,
        KeyCode::F4 => 62,
        KeyCode::F5 => 63,
        KeyCode::F6 => 64,
        KeyCode::F7 => 65,
        KeyCode::F8 => 66,
        KeyCode::F9 => 67,
        KeyCode::F10 => 68,
        KeyCode::NumLock => 69,
        KeyCode::ScrollLock => 70,
        KeyCode::F11 => 87,
        KeyCode::F12 => 88,
        KeyCode::ControlRight => 97,
        KeyCode::AltRight => 100,
        KeyCode::Home => 102,
        KeyCode::ArrowUp => 103,
        KeyCode::PageUp => 104,
        KeyCode::ArrowLeft => 105,
        KeyCode::ArrowRight => 106,
        KeyCode::End => 107,
        KeyCode::ArrowDown => 108,
        KeyCode::PageDown => 109,
        KeyCode::Insert => 110,
        KeyCode::Delete => 111,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_tracker() -> (
        PrimaryExitTracker,
        Arc<ParkingMutex<std::collections::HashMap<u32, String>>>,
        Arc<ParkingMutex<std::collections::HashSet<u32>>>,
    ) {
        let panes = Arc::new(ParkingMutex::new(vec![PaneRegistration {
            pane_id: "game_surface".to_string(),
            is_primary: true,
            follow_dock: false,
            configured_client_size: None,
            target_size: (1920, 1080),
            last_configured_size: Arc::new(ParkingMutex::new((0, 0))),
            slot: Arc::new(ParkingMutex::new(ExternalSurfaceSlot::default())),
            child_pid: None,
            surface_id: Arc::new(AtomicU32::new(u32::MAX)),
            active_surface_id: Arc::new(AtomicU32::new(u32::MAX)),
            shm_texture: Arc::new(ParkingMutex::new(None)),
            match_app_id: None,
        }]));
        let s2p = Arc::new(ParkingMutex::new(std::collections::HashMap::new()));
        let splash = Arc::new(ParkingMutex::new(std::collections::HashSet::new()));
        let tracker = PrimaryExitTracker::new(
            "test-win".to_string(),
            panes,
            s2p.clone(),
            splash.clone(),
        );
        (tracker, s2p, splash)
    }

    #[test]
    fn centered_rect_in_output_centers_and_clamps() {
        assert_eq!(centered_rect_in_output(1920, 1080, 600, 300), (660, 390, 600, 300));
        assert_eq!(centered_rect_in_output(1280, 720, 640, 360), (320, 180, 640, 360));
        assert_eq!(centered_rect_in_output(1280, 720, 2560, 1440), (0, 0, 1280, 720));
    }

    #[test]
    fn exit_tracker_blocks_exit_while_pgroup_alive_and_on_splash_unmap() {
        let (tracker, s2p, splash) = make_test_tracker();
        let t0 = std::time::Instant::now();
        let grace = Duration::from_millis(PRIMARY_EXIT_GRACE_MS);

        // Splash maps and unmaps before game starts: must never arm exit.
        s2p.lock().insert(10, "game_surface".to_string());
        splash.lock().insert(10);
        assert_eq!(tracker.count_managed_primary_surfaces(), 0);
        tracker.on_surface_closed("game_surface", 10);
        assert!(!tracker.should_exit_after_grace(t0 + Duration::from_secs(5), grace));

        // Managed launcher maps and presents, then unmaps while process group is still alive.
        tracker.set_primary_group_alive(true);
        s2p.lock().insert(20, "game_surface".to_string());
        tracker.note_primary_presented();
        assert_eq!(tracker.count_managed_primary_surfaces(), 1);
        tracker.on_surface_closed("game_surface", 20);
        assert_eq!(tracker.count_managed_primary_surfaces(), 0);
        assert!(!tracker.should_exit_after_grace(t0 + Duration::from_secs(10), grace));

        // Process group exits: must wait the 1.5s grace period before firing exit.
        tracker.set_primary_group_alive(false);
        assert!(!tracker.should_exit_after_grace(t0, grace));
        assert!(!tracker.should_exit_after_grace(t0 + Duration::from_millis(1400), grace));

        // If a new managed game surface appears before 1.5s, the grace timer resets.
        s2p.lock().insert(30, "game_surface".to_string());
        assert!(!tracker.should_exit_after_grace(t0 + Duration::from_millis(1600), grace));
        tracker.on_surface_closed_at("game_surface", 30, t0 + Duration::from_millis(1800));
        assert!(!tracker.should_exit_after_grace(t0 + Duration::from_millis(2000), grace));
        assert!(tracker.should_exit_after_grace(t0 + Duration::from_millis(3600), grace));
    }

    #[test]
    fn non_primary_frame_guard_blocks_auxiliary_surfaces() {
        let active = AtomicU32::new(u32::MAX);
        // First surface seeds active_sid when unset.
        assert!(should_apply_non_primary_frame(&active, 42));
        assert_eq!(active.load(Ordering::SeqCst), 42);
        // Active toplevel continues to apply.
        assert!(should_apply_non_primary_frame(&active, 42));
        // Secondary auxiliary surface is rejected and does not overwrite texture.
        assert!(!should_apply_non_primary_frame(&active, 99));
        assert_eq!(active.load(Ordering::SeqCst), 42);
    }
}
