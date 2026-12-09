use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use std::path::PathBuf;

use once_cell::sync::OnceCell;
use log::{info, error, debug, trace, warn};

use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize as WinitPhysicalSize;
use dpi::PhysicalSize as ServoPhysicalSize;
use winit::event::{WindowEvent, MouseScrollDelta};
#[cfg(target_os = "linux")]
use winit::event::{DeviceEvent, DeviceId};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy, ControlFlow};
#[cfg(target_os = "linux")]
use winit::event_loop::DeviceEvents;
use winit::window::{Window, WindowId, CursorIcon};
use winit::raw_window_handle::{HasWindowHandle, HasDisplayHandle};

#[cfg(target_os = "macos")]
use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial};
#[cfg(target_os = "linux")]
use winit::platform::x11::WindowAttributesExtX11;
#[cfg(target_os = "linux")]
use winit::platform::wayland::WindowAttributesExtWayland;

use servo::{
    ServoBuilder,
    WebViewBuilder, WindowRenderingContext, RenderingContext,
    InputEvent, KeyboardEvent as ServoKeyboardEvent,
    KeyState, Location, Modifiers,
    MouseButton as ServoMouseButton, MouseButtonAction, MouseButtonEvent, MouseMoveEvent,
    MouseLeftViewportEvent,
    WheelEvent, WheelDelta, WheelMode,
    TouchEvent, TouchEventType, TouchId, TouchPointerType,
    UserContentManager,
    DeviceIndependentPixel, DevicePixel,
};
use euclid::{Point2D, Scale};
use dark_light;

use crate::window::{
    WindowInstance, PaneInstance, WindowMetadata, DragRegionPayload, SelectPromptWrapper,
    ActiveSelectPrompt, WindowOptions, PaneOptions, ScrollbarConfig,
    map_winit_key, map_winit_code, map_winit_modifiers,
};
use crate::layout::{
    begin_gutter_drag, hit_test_gutters, Axis, PaneAnchor, StagedLayout, DOCK_INNER_ID,
};
use crate::server::{WS_SENDERS, WS_PENDING};
use crate::delegate::LotusPaneDelegate;
use crate::gl::{self};
use crate::vfs::{ByteLimitedLruCache, EncryptedVfs};
use crate::window_state::{self, WindowStateManager};
use crate::platform;

use napi::threadsafe_function::{ErrorStrategy, ThreadsafeFunction, ThreadsafeFunctionCallMode};

pub(crate) static EVENT_LOOP_PROXY: OnceCell<EventLoopProxy<EngineCommand>> = OnceCell::new();

// Global app state (thread-safe metadata only, no Rc types)
pub(crate) static APP_STATE: OnceCell<Arc<Mutex<AppState>>> = OnceCell::new();

pub const MSG_TYPE_CONTROL: u8 = 0x01;
pub const MSG_TYPE_DATA: u8 = 0x02;

static TRUSTED_ORIGINS: OnceCell<Arc<dashmap::DashSet<String>>> = OnceCell::new();

pub(crate) fn get_trusted_origins() -> Arc<dashmap::DashSet<String>> {
    TRUSTED_ORIGINS.get_or_init(|| {
        let set = Arc::new(dashmap::DashSet::new());
        set.insert("lotus-resource://localhost".to_string());
        set
    }).clone()
}

/// Track-1 / Axum trust-list normalization (WHATWG-aligned IpcTrust).
/// Delegates to [`crate::origin`] — see `testdata/origin_golden.json`.
pub(crate) fn normalize_origin(raw: &str) -> Option<String> {
    crate::origin::normalize_origin_ipc(raw)
}

#[inline]
pub(crate) fn fast_exit(code: i32) -> ! {
    #[cfg(unix)]
    unsafe {
        libc::_exit(code);
    }
    #[cfg(not(unix))]
    std::process::exit(code);
}

#[cfg(target_os = "linux")]
pub fn detect_linux_theme_robust() -> dark_light::Mode {
    // 1. Check environment variables populated by the Node Host launcher
    if let Ok(theme) = std::env::var("LOTUS_SYSTEM_THEME") {
        if theme.eq_ignore_ascii_case("dark") {
            return dark_light::Mode::Dark;
        } else if theme.eq_ignore_ascii_case("light") {
            return dark_light::Mode::Light;
        }
    }
    if let Ok(gtk) = std::env::var("GTK_THEME") {
        let lower = gtk.to_lowercase();
        if lower.contains("-dark") || lower.contains(":dark") {
            return dark_light::Mode::Dark;
        }
    }

    // 2. Delegate to the standard dark_light crate without invoking any external subprocesses (e.g. gsettings)
    dark_light::detect()
}

pub(crate) struct AppState {
    pub(crate) window_metadata: HashMap<String, WindowMetadata>,
    pub(crate) window_states: WindowStateManager,
    pub(crate) ipc_server_port: u16,
    pub(crate) ipc_server_token: String,
    pub(crate) msgpackr_source: String,
    pub(crate) profiling: bool,
    pub(crate) _start_time: Instant,
    pub(crate) window_start_times: HashMap<String, Instant>,
    pub(crate) vfs: Option<Arc<EncryptedVfs>>,
    pub(crate) resource_cache: ByteLimitedLruCache,
}

// Track-1 userscripts live in `crate::userscripts` (include_str! embedded).
use crate::userscripts::{classify_pane_role, populate_track1_ucm, PaneScriptEnv};

#[derive(Debug)]
pub enum EngineCommand {
    Wake,
    // App-level commands
    CreateWindow(WindowOptions, String), // options, window_id
    Quit,

    // Window-specific commands (all take window ID)
    LoadUrl(String, String, String), // window_id, pane_id, url
    IpcMessage(String, Vec<u8>), // window_id, raw_bytes
    IpcMessages(String, Vec<Vec<u8>>),
    Resize(String, winit::dpi::PhysicalSize<u32>), // window_id, size
    SetPosition(String, winit::dpi::PhysicalPosition<i32>), // window_id, position
    SetAlwaysOnTop(String, bool), // window_id, flag
    RequestAttention(String), // window_id
    SetTitle(String, String), // window_id, title
    CloseWindow(String), // window_id
    SetDecorations(String, bool), // window_id, decorations
    ExecuteScript(String, String, String), // window_id, pane_id, script
    ShowWindow(String), // window_id
    HideWindow(String), // window_id
    UpdateDragRegions(String, String, Vec<euclid::Rect<f32, servo::DevicePixel>>, Vec<euclid::Rect<f32, servo::DevicePixel>>), // window_id, pane_id, drag_regions, no_drag_regions
    MinimizeWindow(String), // window_id
    UnminimizeWindow(String), // window_id
    MaximizeWindow(String), // window_id
    UnmaximizeWindow(String), // window_id
    FocusWindow(String), // window_id
    AnimatingChanged(String, String, bool), // window_id, pane_id, animating
    NewFrameReady(String, String), // window_id, pane_id
    RedrawWindow(String), // window_id
    /// Nested Wayland/X11 client cursor (shape or bitmap) → host winit cursor.
    #[cfg(target_os = "linux")]
    NestedCursor {
        window_id: String,
        cursor: crate::wayland::NestedCursor,
        /// True when the seat cursor came from the primary/game pane.
        from_primary: bool,
    },
    /// Primary game activated/released zwp_pointer_constraints lock/confine.
    #[cfg(target_os = "linux")]
    NestedPointerLock {
        window_id: String,
        active: bool,
    },
    SetMinInnerSize(String, Option<winit::dpi::PhysicalSize<u32>>), // window_id, size (None = remove constraint)
    SetMaxInnerSize(String, Option<winit::dpi::PhysicalSize<u32>>), // window_id, size (None = remove constraint)

    // Pane-specific commands
    CreatePane(String, String, String, euclid::Rect<f32, servo::DeviceIndependentPixel>, i32, PaneAnchor, u32, bool, Option<String>), // window_id, pane_id, url, rect, z_index, anchor, dock_order, visible, preload_script
    /// Linux sandbox remote pane (SHM + supervisor). Not available on Windows.
    #[cfg(target_os = "linux")]
    CreateRemotePane {
        window_id: String,
        pane_id: String,
        ro_fd: std::os::unix::io::RawFd,
        shm_size: usize,
        ack_rw_fd: std::os::unix::io::RawFd,
        rect: euclid::Rect<f32, servo::DeviceIndependentPixel>,
        z_index: i32,
        anchor: PaneAnchor,
        dock_order: u32,
        visible: bool,
        max_shm_width: Option<u32>,
        max_shm_height: Option<u32>,
    },
    RemovePane(String, String), // window_id, pane_id
    SetPaneRect(String, String, euclid::Rect<f32, servo::DeviceIndependentPixel>), // window_id, pane_id, rect
    /// Move dock quad without Servo/external configure — texture scales into the new rect.
    /// Final size/position commit still uses SetPaneRect.
    SetPaneRectVisual(String, String, euclid::Rect<f32, servo::DeviceIndependentPixel>),
    /// Update dock thickness without clearing the pane's anchor.
    /// Left/Right consume `width`; Top/Bottom consume `height`; Fill/None are no-ops.
    SetPaneSize(String, String, f32, f32), // window_id, pane_id, width, height
    SetPaneWeight(String, String, f32), // window_id, pane_id, weight
    SetSplitWeights(String, String, String), // window_id, split_id, JSON map|array
    SetSplitSizes(String, String, String), // window_id, split_id, JSON map|array
    BeginLayoutBatch(String), // window_id
    EndLayoutBatch(String), // window_id — flush one recalculate_layout
    SetPaneVisible(String, String, bool), // window_id, pane_id, visible
    SetPaneKeepAliveWhenHidden(String, String, bool), // window_id, pane_id, keep_alive
    SetPaneGameModeTouch(String, String, bool), // window_id, pane_id, enabled
    SendPaneActivityHeartbeat(String, String, f64, f64), // window_id, pane_id, x, y
    HasCookies {
        url: String,
        names: Vec<String>,
        reply: std::sync::mpsc::Sender<Result<HashMap<String, bool>, String>>,
    },
    #[cfg(target_os = "linux")]
    GetNestedWaylandInfo {
        window_id: String,
        reply: std::sync::mpsc::Sender<Option<(String, String)>>,
    },
    SetPanePassthrough(String, String, bool), // window_id, pane_id, pointer_passthrough
    SetPaneBackdropBlur(
        String,
        String,
        Option<crate::gl::kawase::BackdropBlurConfig>,
    ), // window_id, pane_id, blur config
    FocusPane(String, String), // window_id, pane_id
    #[cfg(target_os = "linux")]
    AttachRemotePaneInput(String, String, std::os::unix::io::RawFd), // window_id, pane_id, fd
    /// Keep a remote pane docked+visible (so it receives compositor vsync) while a host
    /// crash-chrome pane covers it as a high-z absolute overlay. Used during crash UI and
    /// respawn so we never gate first-frame production on revealing the remote early.
    #[cfg(target_os = "linux")]
    CoverRemoteWithCrashChrome {
        window_id: String,
        remote_pane_id: String,
        crash_pane_id: String,
    },
    /// After a successor engine is attached: invalidate stale GL/SHM cache and arm the
    /// gate that emits `remote-frame-composited` once a fresh frame is uploaded.
    #[cfg(target_os = "linux")]
    ArmCrashCoverFreshFrame {
        window_id: String,
        remote_pane_id: String,
    },
    /// Lift cover bookkeeping after JS hides crash chrome.
    #[cfg(target_os = "linux")]
    ClearRemoteCrashCover {
        window_id: String,
        remote_pane_id: String,
    },

    // Embedder control commands
    ShowSelectControl {
        window_id: String,
        pane_id: String,
        prompt: SelectPromptWrapper,
    },
    HideSelectControl {
        window_id: String,
        control_id: servo::EmbedderControlId,
    },
    UpdateSelectControl {
        window_id: String,
        control_id: String,
        selected_indices: Vec<u32>,
    },
    SubmitSelectControl {
        window_id: String,
        control_id: String,
        selected_indices: Vec<u32>,
    },
    DismissSelectControl {
        window_id: String,
        control_id: String,
    },
    #[cfg(target_os = "linux")]
    CreateExternalAppPane {
        window_id: String,
        pane_id: String,
        command: String,
        args: Vec<String>,
        rect: euclid::Rect<f32, servo::DeviceIndependentPixel>,
        z_index: i32,
        anchor: PaneAnchor,
        dock_order: u32,
        visible: bool,
        /// `off` | `mirror` | `capture` — host-bus Notify → atrium toast bridge.
        dbus_notifications: String,
        /// App names / desktop-ids to match (case-insensitive), e.g. Discord.
        dbus_notification_apps: Vec<String>,
        /// Extra child env (merged into Command before spawn). Prefer this over
        /// `env KEY=VAL` argv so secrets never appear in /proc/<pid>/cmdline.
        env: std::collections::HashMap<String, String>,
        /// Overlay client buffer tracks dock rect (xdg configure on setRect).
        follow_dock: bool,
        client_width: Option<u32>,
        client_height: Option<u32>,
        client_upscale_sgsr: bool,
        resize_edges: u32,
        resize_anchor: u8,
        resize_min_w: f32,
        resize_min_h: f32,
        resize_max_w: Option<f32>,
        resize_max_h: Option<f32>,
        match_app_id: Option<String>,
        keep_alive_when_hidden: bool,
        game_mode_touch: bool,
        media_role: Option<String>,
        application_id: Option<String>,
    },
    #[cfg(target_os = "linux")]
    SetExternalClientSize {
        window_id: String,
        pane_id: String,
        width: u32,
        height: u32,
    },
    #[cfg(target_os = "linux")]
    SetGameMode(String, bool),
    /// Semantic gamepad action from [`crate::evdev_pad`] → nest IPC / mode toggle.
    #[cfg(target_os = "linux")]
    ControllerPadAction {
        window_id: String,
        action: String,
        dir: Option<String>,
    },
    /// Pad→key inject for the active external dock pane (discordo TUI, etc.).
    #[cfg(target_os = "linux")]
    ControllerPadKey {
        window_id: String,
        pane_id: String,
        keycode: u32,
        pressed: bool,
    },
    #[cfg(target_os = "linux")]
    EvdevTouchFrame {
        window_id: String,
        events: Vec<crate::evdev_touch::EvdevTouchPoint>,
        time_ms: u32,
    },
    #[cfg(target_os = "linux")]
    EvdevTouchCancel {
        window_id: String,
    },
    #[cfg(target_os = "linux")]
    SetOskActive(String, bool),
    #[cfg(target_os = "linux")]
    SetPadKeyForwardPane(String, Option<String>),
    /// Servo tab pane id for direct AtriumFocus inject (Nav/Confirm, no Node hop).
    #[cfg(target_os = "linux")]
    SetPadSpatialFocusPane(String, Option<String>),
    /// Apply host upscaler/sharpen config and ensure shaders (GL thread).
    #[cfg(target_os = "linux")]
    ApplyHostUpscale {
        window_id: String,
        config_json: String,
    },
    #[cfg(target_os = "linux")]
    SetNestInputConfig {
        window_id: String,
        config_json: String,
    },
    #[cfg(target_os = "linux")]
    SetPacingPolicy {
        window_id: String,
        policy: String,
    },
    /// Enable/disable the low-res 32x18 primary game-surface activity probe.
    #[cfg(target_os = "linux")]
    SetGameActivityProbe {
        window_id: String,
        enabled: bool,
        interval_ms: Option<u32>,
    },
    #[cfg(target_os = "linux")]
    RegisterHostHotkey {
        window_id: String,
        id: String,
        /// W3C KeyboardEvent.code (e.g. "F12", "KeyD").
        key: String,
        /// Bitmask: Ctrl=1 Alt=2 Shift=4 Super=8 (lock keys ignored at match).
        modifiers: u32,
    },
    #[cfg(target_os = "linux")]
    UnregisterHostHotkey {
        window_id: String,
        id: String,
    },
    #[cfg(target_os = "linux")]
    ClearHostHotkeys(String),
    #[cfg(target_os = "linux")]
    SetNestClipboardImage {
        window_id: String,
        png_bytes: Vec<u8>,
    },
    #[cfg(target_os = "linux")]
    CaptureNestFrame {
        window_id: String,
        want_game: bool,
        want_game_hud: bool,
        want_full: bool,
        tx: std::sync::mpsc::SyncSender<Result<crate::gl::nest_capture::CapturedNestFrame, String>>,
    },
    /// Borderless fullscreen for the lotus host window itself.
    SetFullscreen(String, bool),
    SetPaneZIndex(String, String, i32),
}

fn intercept_drag_regions(raw_bytes: &[u8], window_id: String) {
    let mut cursor = std::io::Cursor::new(raw_bytes);
    match rmpv::decode::value::read_value(&mut cursor) {
        Ok(batch_val) => {
            trace!("Rust: Intercepted IPC batch value: {:?}", batch_val);
            if let Some(batch) = batch_val.as_array() {
                if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                    // Extract true window_id if it's a composite clientId (window_id:pane_id)
                    let true_window_id = window_id.split(':').next().unwrap_or(&window_id).to_string();

                    for msg in batch {
                        if let Some(pair) = msg.as_array() {
                            if pair.len() >= 2 {
                                if let Some(channel) = pair[0].as_str() {
                                    if channel == "lotus:set-drag-regions" {
                                        match rmpv::ext::from_value::<DragRegionPayload>(pair[1].clone()) {
                                            Ok(payload) => {
                                                let drag_regions = payload.drag.unwrap_or_default().into_iter().map(|r| {
                                                    euclid::Rect::new(
                                                        euclid::Point2D::new(r.x, r.y),
                                                        euclid::Size2D::new(r.width, r.height)
                                                    )
                                                }).collect::<Vec<_>>();
                                                
                                                let no_drag_regions = payload.no_drag.unwrap_or_default().into_iter().map(|r| {
                                                    euclid::Rect::new(
                                                        euclid::Point2D::new(r.x, r.y),
                                                        euclid::Size2D::new(r.width, r.height)
                                                    )
                                                }).collect::<Vec<_>>();
                                                
                                                let pid = payload.pane_id.unwrap_or_else(|| "main".to_string());
                                                info!("Rust: Intercepted {} drag regions for pane '{}' in window '{}': {:?}", drag_regions.len(), pid, true_window_id, drag_regions);
                                                
                                                let _ = proxy.send_event(EngineCommand::UpdateDragRegions(
                                                    true_window_id.clone(),
                                                    pid,
                                                    drag_regions,
                                                    no_drag_regions
                                                ));
                                            },
                                            Err(e) => {
                                                debug!("Rust: Failed to deserialize DragRegionPayload: {:?}", e);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        },
        Err(e) => {
            trace!("Rust: Failed to decode IPC batch as rmpv::Value: {:?}", e);
        }
    }
}


// ------------------------------------------------------------------
// WAKER STRATEGY
// ------------------------------------------------------------------

#[derive(Clone)]
pub struct LotusWaker(EventLoopProxy<EngineCommand>, Arc<AtomicBool>);

impl servo::EventLoopWaker for LotusWaker {
    fn clone_box(&self) -> Box<dyn servo::EventLoopWaker> {
        Box::new(self.clone())
    }
    fn wake(&self) {
        if self.1.swap(true, Ordering::SeqCst) == false {
            let _ = self.0.send_event(EngineCommand::Wake);
        }
    }
}

// ------------------------------------------------------------------
// INTERNAL APP HANDLER (Winit 0.30)
// ------------------------------------------------------------------

static WEBVIEW_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub struct LotusApp {
    servo: Option<servo::Servo>,
    windows: HashMap<String, WindowInstance>,
    winit_id_to_uuid: HashMap<WindowId, String>,
    proxy: EventLoopProxy<EngineCommand>,
    callback: ThreadsafeFunction<(String, Vec<napi::bindgen_prelude::Buffer>), ErrorStrategy::Fatal>,
    pending_wake: Arc<AtomicBool>,
}

impl Drop for LotusApp {
    fn drop(&mut self) {
        info!("Rust: [Teardown] LotusApp dropping, clearing windows first");
        // Drop all WebViews before shutting down Servo to avoid hangs
        self.windows.clear();
        info!("Rust: [Teardown] Windows cleared, shutting down Servo");
        self.servo = None;
    }
}

impl LotusApp {
    pub fn new(
        proxy: EventLoopProxy<EngineCommand>,
        callback: ThreadsafeFunction<(String, Vec<napi::bindgen_prelude::Buffer>), ErrorStrategy::Fatal>,
    ) -> Self {
        let mut app = Self {
            servo: None,
            windows: HashMap::new(),
            winit_id_to_uuid: HashMap::new(),
            proxy,
            callback,
            pending_wake: Arc::new(AtomicBool::new(false)),
        };
        app.ensure_servo();
        app
    }
    
    fn ensure_servo(&mut self) -> &servo::Servo {
        if self.servo.is_none() {
            info!("Rust: Initializing Servo Singleton");
            let mut prefs = servo::prefs::Preferences::default();
            prefs.shell_background_color_rgba = [0.0, 0.0, 0.0, 0.0]; // Transparent
            // removed prefs.gfx_precache_shaders = true so that shaders compile lazily (Option A)
            // prefs.gfx_precache_shaders = true;

            let mut opts = servo::Opts::default();
            if let Ok(ua) = std::env::var("LOTUS_SERVO_USER_AGENT") {
                let trimmed = ua.trim();
                if !trimmed.is_empty() {
                    prefs.user_agent = trimmed.to_string();
                    info!("Rust: Servo custom user_agent configured");
                }
            }
            if let Ok(profile_dir) = std::env::var("LOTUS_SERVO_PROFILE_DIR") {
                let trimmed = profile_dir.trim();
                if !trimmed.is_empty() {
                    let path = PathBuf::from(trimmed);
                    let _ = std::fs::create_dir_all(&path);
                    opts.config_dir = Some(path);
                    info!("Rust: Servo persistent profile dir: {:?}", opts.config_dir);
                }
            }

            let waker = LotusWaker(self.proxy.clone(), self.pending_wake.clone());
            let servo = ServoBuilder::default()
                .opts(opts)
                .event_loop_waker(Box::new(waker))
                .preferences(prefs)
                .build();
            servo.setup_logging();
            self.servo = Some(servo);
        }
        self.servo.as_ref().unwrap()
    }

    /// Apply pad input from the dedicated queue (not the winit EngineCommand FIFO).
    /// `allow_focus_step`: take at most one Nav/Confirm (once per about_to_wait /
    /// present). UserEvent drains edges only so RedrawWindow storms cannot burst Nav.
    /// `event_loop` is required so ToggleOverlay can re-wear game cursor shoes.
    #[cfg(target_os = "linux")]
    fn drain_pad_input(
        &mut self,
        allow_focus_step: bool,
        event_loop: Option<&ActiveEventLoop>,
    ) {
        let pending = crate::evdev_pad::drain_pending_pad(allow_focus_step);
        if pending.is_empty() {
            return;
        }
        let mut injected = false;
        for item in pending {
            match item {
                crate::evdev_pad::PendingPadInput::Action {
                    window_id,
                    action,
                    dir,
                } => {
                    if self.apply_controller_pad_action(
                        &window_id,
                        &action,
                        dir,
                        event_loop,
                    ) {
                        injected = true;
                    }
                }
                crate::evdev_pad::PendingPadInput::Key {
                    window_id,
                    pane_id,
                    keycode,
                    pressed,
                } => {
                    self.apply_controller_pad_key(&window_id, &pane_id, keycode, pressed);
                }
            }
        }
        // One spin for the whole batch so AtriumFocus scripts run without
        // per-event NewFrameReady amplification inside a user-event flood.
        if injected {
            if let Some(servo) = &self.servo {
                servo.spin_event_loop();
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn apply_controller_pad_key(
        &mut self,
        window_id: &str,
        pane_id: &str,
        keycode: u32,
        pressed: bool,
    ) {
        let Some(instance) = self.windows.get(window_id) else {
            return;
        };
        let Some(pane) = instance.panes.get(pane_id) else {
            return;
        };
        if let Some(ref input) = pane.external_wayland_input {
            input.send_keyboard_to_pane(pane_id, keycode, pressed);
        } else if let Some(ref ws) = pane.external_wayland_server {
            ws.lock()
                .send_keyboard_to_pane(pane_id, keycode, pressed);
        }
    }

    /// Returns true when a spatial AtriumFocus script was queued.
    #[cfg(target_os = "linux")]
    fn apply_controller_pad_action(
        &mut self,
        window_id: &str,
        action: &str,
        dir: Option<String>,
        event_loop: Option<&ActiveEventLoop>,
    ) -> bool {
        // Mode-local ToggleOverlay: flip Rust/evdev first, Node only mirrors state.
        // Must pass event_loop so nest_wear_game_cursor_shoe can restore custom cursors.
        if action == "ToggleOverlay" {
            let new_game_mode = if let Some(instance) = self.windows.get_mut(window_id) {
                let next = !instance.game_mode;
                if next && instance.nested_compositor.is_none() {
                    warn!(
                        "[lotus-nest] ToggleOverlay→game ignored: nested compositor not started"
                    );
                    return false;
                }
                nest_apply_game_mode(instance, next, event_loop);
                if next {
                    // Re-assert shoes after mode flip (cursor visual + grab sync).
                    nest_wear_game_pointer_shoes(instance, event_loop);
                }
                if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                    crate::evdev_pad::ensure_started(window_id.to_string(), proxy.clone());
                    crate::evdev_touch::ensure_started(window_id.to_string(), proxy.clone());
                }
                // overlay = !game_mode. Closing must force EVIOCGRAB release so
                // pad→game resumes; opening grabs for shell Nav.
                crate::evdev_pad::set_overlay_mode(!next);
                nest_sync_evdev_touch_capture(instance);
                if next {
                    crate::evdev_pad::set_key_forward_pane(None);
                }
                push_renderer_ipc(
                    window_id,
                    "nest:game-mode",
                    serde_json::json!({ "game_mode": next }),
                );
                instance.overlay_dirty = true;
                if window_is_viewable(instance) {
                    instance.window.request_redraw();
                }
                info!("[lotus-nest] ToggleOverlay → game_mode={}", next);
                next
            } else {
                return false;
            };
            push_host_ipc(
                &self.callback,
                window_id,
                "nest-controller-action",
                serde_json::json!({
                    "action": "ToggleOverlay",
                    "modeHandled": true,
                    "gameMode": new_game_mode,
                }),
            );
            return false;
        }

        #[cfg(target_os = "linux")]
        if let Some(instance) = self.windows.get_mut(window_id) {
            nest_note_input_device(instance, &self.callback, window_id, "controller");
        }

        let spatial = crate::evdev_pad::spatial_focus_pane();
        let handled_spatial = if matches!(action, "Nav" | "Confirm") {
            if let Some(ref pane_id) = spatial {
                if let Some(instance) = self.windows.get_mut(window_id) {
                    let pid = if pane_id == "main" && !instance.panes.contains_key("main") {
                        instance.primary_pane_id.clone()
                    } else {
                        pane_id.clone()
                    };
                    if let Some(pane) = instance.panes.get(&pid) {
                        let script = if action == "Nav" {
                            let d = dir.as_deref().unwrap_or("down");
                            format!(
                                "window.AtriumFocus&&window.AtriumFocus.move({});",
                                serde_json::to_string(d)
                                    .unwrap_or_else(|_| "\"down\"".into())
                            )
                        } else {
                            "window.AtriumFocus&&window.AtriumFocus.confirm();".to_string()
                        };
                        pane.webview.evaluate_javascript(&script, |_| {});
                        instance.overlay_dirty = true;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        if handled_spatial {
            let mut payload =
                serde_json::json!({ "action": action, "spatialHandled": true });
            if let Some(ref d) = dir {
                payload["dir"] = serde_json::Value::String(d.clone());
            }
            push_host_ipc(
                &self.callback,
                window_id,
                "nest-controller-action",
                payload,
            );
            true
        } else {
            let mut payload = serde_json::json!({ "action": action });
            if let Some(ref d) = dir {
                payload["dir"] = serde_json::Value::String(d.clone());
            }
            // Never Blocking-stall the GL thread on Node for pad actions.
            push_host_ipc(
                &self.callback,
                window_id,
                "nest-controller-action",
                payload,
            );
            false
        }
    }
}


mod nest;
pub(crate) use nest::*;

impl ApplicationHandler<EngineCommand> for LotusApp {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {
        // App is ready to create windows
        info!("Rust: Application Resumed");
    }

    #[cfg(target_os = "linux")]
    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        // Dedicated evdev mouse thread handles locked raw aim + clicks atomically;
        // fallback to strictly 1:1 winit XI2 deltas only when evdev is unavailable/disabled.
        if crate::evdev_mouse::is_supplying_mouse() {
            return;
        }
        // Raw relative deltas while the host cursor is grabbed in game mode.
        // Absolute CursorMoved is suppressed while grabbed (avoids aim doubling).
        let DeviceEvent::MouseMotion { delta: (dx, dy) } = event else {
            return;
        };
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        let now_ns = crate::pacing::clock_monotonic_ns();
        for instance in self.windows.values() {
            if !instance.game_mode || !instance.host_pointer_grabbed {
                continue;
            }
            if let Some(ref input) = instance.wayland_input {
                input.push_relative_motion(dx, dy, now_ns);
                crate::pacing::note_input_hw_sample(false);
            } else if let Some(ref ws) = instance.nested_compositor {
                ws.lock().push_relative_motion(dx, dy, now_ns);
                crate::pacing::note_input_hw_sample(false);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.handle_about_to_wait(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: EngineCommand) {
        self.handle_user_event(event_loop, event);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        self.handle_window_event(event_loop, window_id, event);
    }
}

// ------------------------------------------------------------------
// APP STRUCT - Manages global event loop
// ------------------------------------------------------------------


mod commands;
mod render;
mod window_events;
