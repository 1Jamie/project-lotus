//! EngineCommand dispatch for LotusApp.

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
use super::*;

impl LotusApp {
    pub(super) fn handle_user_event(&mut self, event_loop: &ActiveEventLoop, event: EngineCommand) {
        // Edges only (Tab/Toggle) — Nav/Confirm wait for about_to_wait so a
        // RedrawWindow flood cannot burst-apply focus steps.
        #[cfg(target_os = "linux")]
        self.drain_pad_input(false, Some(event_loop));

        // High-frequency user events must NOT spin Servo here. winit drains the
        // entire user-event queue before RedrawRequested; spin → NewFrameReady →
        // more queue entries livelocks paint for 1–2s, then pad Nav snaps catch-up.
        // about_to_wait spins once per loop turn instead.
        let skip_spin = match &event {
            EngineCommand::Wake
            | EngineCommand::RedrawWindow(_)
            | EngineCommand::NewFrameReady(_, _)
            | EngineCommand::ExecuteScript(_, _, _)
            | EngineCommand::UpdateDragRegions(_, _, _, _)
            | EngineCommand::IpcMessage(_, _)
            | EngineCommand::IpcMessages(_, _)
            | EngineCommand::ApplyHostUpscale { .. } => true,
            #[cfg(target_os = "linux")]
            EngineCommand::NestedCursor { .. }
            | EngineCommand::NestedPointerLock { .. }
            | EngineCommand::ControllerPadAction { .. }
            | EngineCommand::ControllerPadKey { .. }
            | EngineCommand::SetGameActivityProbe { .. } => true,
            _ => false,
        };
        if !skip_spin {
            if let Some(servo) = &self.servo {
                servo.spin_event_loop();
            }
        }
        match event {
            EngineCommand::Wake => {
                self.pending_wake.store(false, Ordering::SeqCst);
                // trace!("Rust: Wake received");
            },
            EngineCommand::CreateWindow(options, window_id) => {
                info!("Rust: CreateWindow received for {}", window_id);
                let creation_start = Instant::now();
                
                if let Some(state) = APP_STATE.get() {
                    if let Ok(mut s) = state.lock() {
                        s.window_start_times.insert(window_id.clone(), creation_start);
                    }
                }

                
                // Detect Theme explicitly
                #[cfg(target_os = "linux")]
                let mode = detect_linux_theme_robust();
                #[cfg(not(target_os = "linux"))]
                let mode = dark_light::detect();

                info!("Rust: Detected system theme mode: {:?}", mode);
                
                let theme = match mode {
                    dark_light::Mode::Dark => Some(winit::window::Theme::Dark),
                    dark_light::Mode::Light => Some(winit::window::Theme::Light),
                    dark_light::Mode::Default => None,
                };
                
                if let Some(t) = theme {
                     info!("Rust: Setting winit window theme to: {:?}", t);
                } else {
                     info!("Rust: Winit window theme set to None (Default)");
                }

                // Game Mode: create unmapped, set STEAM_GAME, then map, then EGL.
                // Tagging after map+present lets steamcompmgr hold the first two
                // commits unretired and wedges Present #3. Map still happens before
                // EGL so steamcompmgr gets commits (unmapped swaps never retire).
                #[cfg(target_os = "linux")]
                let gamescope_host = is_gamescope_session();
                #[cfg(not(target_os = "linux"))]
                let gamescope_host = false;

                #[cfg(target_os = "linux")]
                let (create_w, create_h) = if gamescope_host {
                    x11_root_size(&gamescope_x11_display())
                        .filter(|(w, h)| *w > 1 && *h > 1)
                        .unwrap_or((options.width, options.height))
                } else {
                    (options.width, options.height)
                };
                #[cfg(not(target_os = "linux"))]
                let (create_w, create_h) = (options.width, options.height);

                info!(
                    "Rust: Creating window with visible=false (pre-tag), transparent={}, size={}x{} gamescope={}",
                    options.transparent, create_w, create_h, gamescope_host
                );

                let mut window_attrs = Window::default_attributes()
                    .with_title(options.title.clone())
                    .with_inner_size(WinitPhysicalSize::new(create_w, create_h))
                    .with_decorations(!options.frameless)
                    .with_visible(false)
                    .with_transparent(options.transparent)
                    .with_theme(theme);

                // NOTE: We intentionally do NOT set no_redirection_bitmap here.
                // WS_EX_NOREDIRECTIONBITMAP requires a DirectComposition visual tree to
                // display content. ANGLE/surfman create a regular DXGI swap chain for the
                // HWND which is NOT compatible with that flag — the window becomes fully
                // transparent/invisible rather than showing the rendered content.

                #[cfg(target_os = "linux")]
                if let Some(class) = &options.wm_class {
                    // Use the class name for both instance and class for simplicity, or split it if needed.
                    // X11
                    // X11
                    window_attrs = WindowAttributesExtX11::with_name(window_attrs, class.clone(), class.clone());
                    // Wayland
                    window_attrs = WindowAttributesExtWayland::with_name(window_attrs, class.clone(), class.clone());
                }

                if options.restore_state {
                    if let Some(state) = APP_STATE.get() {
                        if let Ok(s) = state.lock() {
                            if let Some(ws) = s.window_states.get_window_state(&window_id) {
                                window_attrs = window_attrs
                                    .with_inner_size(WinitPhysicalSize::new(ws.width, ws.height))
                                    .with_position(winit::dpi::PhysicalPosition::new(ws.x, ws.y));
                            }
                        }
                    }
                }

                let window = match event_loop.create_window(window_attrs) {
                    Ok(w) => Arc::new(w),
                    Err(e) => {
                        error!("Failed to create window: {}", e);
                        return;
                    }
                };

                let winit_id = window.id();

                // Relative mouse deltas for FPS lock (DeviceEvent::MouseMotion).
                // Always (not WhenFocused): gamescope focus reports are flaky, and we
                // still want raw deltas whenever host grab is on.
                #[cfg(target_os = "linux")]
                event_loop.listen_device_events(DeviceEvents::Always);

                // STEAM_GAME before map + before Present #1 (gamescope only).
                #[cfg(target_os = "linux")]
                if gamescope_host {
                    tag_window_for_gamescope(&window);
                    window.set_visible(true);
                    nest_host_diag(
                        "gamescope: STEAM_GAME tagged then mapped before EGL surface",
                    );
                    // ScreenCast backend → Gamescope PipeWire node for Discord Go Live.
                    crate::dbus_screencast::ensure_started(&window_id);
                }

                let display_handle = match window.display_handle() {
                    Ok(h) => h,
                    Err(e) => {
                        error!("Failed to get display handle: {}", e);
                        return;
                    }
                };
                let window_handle = match window.window_handle() {
                    Ok(h) => h,
                    Err(e) => {
                        error!("Failed to get window handle: {}", e);
                        return;
                    }
                };
                let size = window.inner_size();

                // Surfman Connection::from_display_handle(winit) — same X11 Display*
                // as winit so Mesa DRI3 PRESENT IDLE/COMPLETE events are pumped.
                #[cfg(target_os = "linux")]
                nest_host_diag(
                    "host EGL via WindowRenderingContext::from_display_handle (shared winit Display)",
                );

                let rendering_context = match WindowRenderingContext::new(
                    display_handle,
                    window_handle,
                    size
                ) {
                    Ok(ctx) => Rc::new(ctx),
                    Err(e) => {
                        error!("Failed to create rendering context: {:?}", e);
                        return;
                    }
                };

                let _ = rendering_context.make_current();

                // Gamescope Xwayland: interval 1 deadlocks (buffers never retire on
                // vblank). Interval 0 + Fixed software FIFO in atrium_host_present.
                #[cfg(target_os = "linux")]
                if gamescope_host {
                    nest_set_egl_swap_interval(0);
                }

                let gl = rendering_context.glow_gl_api();

                // Apply Vibrancy/Transparency effects
                if options.transparent {
                    #[cfg(target_os = "macos")]
                    {
                        let _ = apply_vibrancy(&window, NSVisualEffectMaterial::HudWindow, None, None);
                    }
                    
                    #[cfg(target_os = "windows")]
                    {
                        //there might be an issue with the blur on windows through egl/angle so commenting out for now
                        // Try Mica first, fall back to blur
                        // let _ = apply_mica(&window, None)
                        //    .or_else(|_| apply_blur(&window, None));
                    }
                }
                
                let servo = self.ensure_servo().clone();
                
                // Get msgpackr source, port and token from state
                let mut panes = HashMap::new();
                let mut primary_pane_id = "main".to_string();
                
                // 1. Setup shared components
                let hidpi_scale_factor_val = window.scale_factor() as f32;
                let hidpi_scale_factor = Scale::<f32, DeviceIndependentPixel, DevicePixel>::new(hidpi_scale_factor_val);
                
                let (msgpackr_source, port, token) = if let Some(state) = APP_STATE.get() {
                    if let Ok(s) = state.lock() {
                        (s.msgpackr_source.clone(), s.ipc_server_port, s.ipc_server_token.clone())
                    } else { ("".to_string(), 0, "".to_string()) }
                } else { ("".to_string(), 0, "".to_string()) };

                let scrollbar_config = ScrollbarConfig {
                    enabled: options.scrollbars_enabled.unwrap_or(true),
                    theme: options.scrollbar_theme.unwrap_or_else(|| "auto".to_string()),
                    auto_hide: options.scrollbar_auto_hide.unwrap_or(true),
                    width: options.scrollbar_width.unwrap_or(8),
                };

                let mut effective_trusted_origins: Vec<String> = Vec::new();
                if let Some(list) = &options.trusted_origins {
                    for o in list {
                        if let Some(norm) = normalize_origin(o) {
                            if !effective_trusted_origins.contains(&norm) {
                                effective_trusted_origins.push(norm);
                            }
                        }
                    }
                    if options.root.is_some() && !effective_trusted_origins.contains(&"lotus-resource://localhost".to_string()) {
                        effective_trusted_origins.push("lotus-resource://localhost".to_string());
                    }
                } else {
                    effective_trusted_origins.push("lotus-resource://localhost".to_string());
                    if let Some(initial) = &options.initial_url {
                        if let Some(norm) = normalize_origin(initial) {
                            if !effective_trusted_origins.contains(&norm) {
                                effective_trusted_origins.push(norm);
                            }
                        }
                    }
                }

                let trusted_set = get_trusted_origins();
                for o in &effective_trusted_origins {
                    // Never insert opaque "null" — it must not grant trust via membership.
                    if crate::origin::origin_grants_trust(o) {
                        trusted_set.insert(o.clone());
                    }
                }

                let origins_json = serde_json::to_string(&effective_trusted_origins)
                    .unwrap_or_else(|_| "[\"lotus-resource://localhost\"]".to_string());

                // UNIFIED PIPELINE: Every window is a multi-pane layout.
                // If options.panes is empty, synthesize a single 'main' fill pane.
                let mut effective_panes = options.panes.clone();
                if effective_panes.is_empty() {
                    effective_panes.push(PaneOptions {
                        id: "main".to_string(),
                        url: options.initial_url.clone().unwrap_or_else(|| "about:blank".to_string()),
                        x: 0.0,
                        y: 0.0,
                        width: size.width as f64 / hidpi_scale_factor_val as f64,
                        height: size.height as f64 / hidpi_scale_factor_val as f64,
                        z_index: 0,
                        visible: true,
                        anchor: Some(if options.auto_resize_main { 1 } else { 0 }),
                        dock_order: Some(0),
                        preload_script: options.preload_script.clone(),
                    });
                }

                for (i, pane_opt) in effective_panes.iter().enumerate() {
                    if i == 0 { primary_pane_id = pane_opt.id.clone(); }
                    
                    let p_rect = euclid::Rect::new(
                        euclid::Point2D::new(pane_opt.x as f32, pane_opt.y as f32),
                        euclid::Size2D::new(pane_opt.width as f32, pane_opt.height as f32)
                    );
                    
                    let p_physical_w = (p_rect.width() * hidpi_scale_factor_val).round() as u32;
                    let p_physical_h = (p_rect.height() * hidpi_scale_factor_val).round() as u32;
                    // OpenGL requires at least 1x1 for framebuffer completeness
                    let p_physical_w = p_physical_w.max(1);
                    let p_physical_h = p_physical_h.max(1);

                    let p_offscreen = Rc::new(crate::gl::LotusPaneContext::new(
                        rendering_context.clone(),
                        ServoPhysicalSize::new(p_physical_w, p_physical_h),
                    ));
                    let p_ready_to_repaint = Arc::new(AtomicBool::new(true));
                    let p_delegate = Rc::new(LotusPaneDelegate {
                        window: window.clone(),
                        window_id: window_id.clone(),
                        pane_id: pane_opt.id.clone(),
                        proxy: self.proxy.clone(),
                        ready_to_repaint: p_ready_to_repaint.clone(),
                    });
                    
                    let p_ucm = Rc::new(UserContentManager::new(&servo));
                    let theme_str = match mode { dark_light::Mode::Dark => "dark", _ => "light" };
                    let env_preload = std::env::var("LOTUS_SERVO_PRELOAD_SCRIPT").ok();
                    let eff_preload = pane_opt
                        .preload_script
                        .as_deref()
                        .or(options.preload_script.as_deref())
                        .or(env_preload.as_deref());
                    populate_track1_ucm(&p_ucm, &PaneScriptEnv {
                        role: classify_pane_role(&pane_opt.id, false),
                        msgpackr_source: msgpackr_source.as_str(),
                        origins_json: &origins_json,
                        port,
                        token: &token,
                        window_id: &window_id,
                        pane_id: &pane_opt.id,
                        theme: Some(theme_str),
                        scrollbar: Some(&scrollbar_config),
                        preload_script: eff_preload,
                    });
                    
                    let mut p_builder = WebViewBuilder::new(&servo, p_offscreen.clone())
                        .delegate(p_delegate)
                        .hidpi_scale_factor(hidpi_scale_factor)
                        .user_content_manager(p_ucm);
                    
                    if let Ok(u) = url::Url::parse(&pane_opt.url) {
                        p_builder = p_builder.url(u);
                    }

                    let p_initial_size = ServoPhysicalSize::new(p_physical_w, p_physical_h);
                    let pane = PaneInstance {
                        id: pane_opt.id.clone(),
                        webview: p_builder.build(),
                        rect: p_rect,
                        last_notified_rect: None,
                        last_physical_rect: euclid::default::Rect::new(
                            euclid::default::Point2D::new(0, 0),
                            euclid::default::Size2D::new(p_physical_w as i32, p_physical_h as i32)
                        ),
                        z_index: pane_opt.z_index,
                        anchor: PaneAnchor::from(pane_opt.anchor.unwrap_or(0)),
                        dock_order: pane_opt.dock_order.unwrap_or(0),
                        animating: false,
                        is_dirty: true,
                        needs_repaint: false,
                        needs_repaint_since: None,
                        is_visible: false,
                        pointer_passthrough: false,
                        backdrop_blur: None,
                        drag_regions: Vec::new(),
                        no_drag_regions: Vec::new(),
                        offscreen_ctx: p_offscreen,
                        servo_busy: false,
                        pending_servo_size: None,
                        requested_servo_size: p_initial_size,
                        current_servo_size: p_initial_size,
                        ready_to_repaint: p_ready_to_repaint,
                        ready_frame_size: None,
                        first_frame_painted: false,
                        first_frame_painted_time: None,
                        pending_physical_rect: None,
                        is_resizing: false,
                        pending_visible: pane_opt.visible,
                        ghost_tex: None,
                        ghost_tex_size: None,
                        ghost_valid: false,
                        frame_seq: 0,
                        last_presented_seq: 0,
                        is_remote: false,
                        remote_input_fd: None,
                        resize_generation: 0,
                        under_crash_cover: false,
                        await_host_composited_frame: false,
                        #[cfg(target_os = "linux")]
                        external_surface_slot: None,
                        #[cfg(target_os = "linux")]
                        external_wayland_server: None,
                        #[cfg(target_os = "linux")]
                        external_wayland_input: None,
                        #[cfg(target_os = "linux")]
                        external_child_pid: None,
                        #[cfg(target_os = "linux")]
                        external_session_tag: None,
                        #[cfg(target_os = "linux")]
                        external_follow_dock: false,
                        #[cfg(target_os = "linux")]
                        external_client_upscale_sgsr: false,
                        overlay_resize: None,
                        keep_alive_when_hidden: false,
                        game_mode_touch: false,
                    };
                    panes.insert(pane_opt.id.clone(), pane);
                }

                let mut id_shifters = Vec::new();
                let shifter = WebViewBuilder::new(&servo, rendering_context.clone()).build();
                let shifter_count = WEBVIEW_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                info!("Rust: Created Shifter WebView #{}", shifter_count);
                id_shifters.push(shifter);

                let initial_layout = StagedLayout {
                    panes: HashMap::new(),
                    width: size.width,
                    height: size.height,
                    scale_factor: hidpi_scale_factor_val,
                };

                let layout_root = {
                    let synth = || {
                        let layout_synth: Vec<(String, crate::layout::PaneAnchor, u32, f32, f32)> = panes
                            .iter()
                            .map(|(id, p)| {
                                (id.clone(), p.anchor, p.dock_order, p.rect.size.width, p.rect.size.height)
                            })
                            .collect();
                        crate::layout::synthesize_dock_root(&layout_synth)
                    };
                    if let Some(ref layout_str) = options.layout {
                        match serde_json::from_str::<serde_json::Value>(layout_str) {
                            Ok(layout_json) => match crate::layout::parse_layout_json(&layout_json) {
                                Ok(tree) => {
                                    if let Err(dup) = tree.validate_unique_ids() {
                                        error!("Rust: duplicate layout id '{}'; synthesizing", dup);
                                        synth()
                                    } else {
                                        tree
                                    }
                                }
                                Err(e) => {
                                    error!("Rust: failed to parse layout tree ({}); synthesizing", e);
                                    synth()
                                }
                            },
                            Err(e) => {
                                error!("Rust: layout JSON invalid ({}); synthesizing", e);
                                synth()
                            }
                        }
                    } else {
                        synth()
                    }
                };

                let mut instance = WindowInstance {
                    window_id: window_id.clone(),
                    panes,
                    active_layout: initial_layout.clone(),
                    staged_layout: initial_layout,
                    active_pane_id: primary_pane_id.clone(),
                    primary_pane_id,
                    last_mouse_down_pane_id: None,
                    pressed_mouse_buttons: Vec::new(),
                    active_touches: HashMap::new(),
                    #[cfg(target_os = "linux")]
                    pressed_external_buttons: Vec::new(),
                    #[cfg(target_os = "linux")]
                    pressed_external_keys: Vec::new(),
                    rendering_context,
                    gl,
                    window: window.clone(),
                    last_mouse_pos: Point2D::new(0.0, 0.0),
                    is_mouse_down: false,
                    modifiers: Modifiers::default(),
                    frameless: options.frameless,
                    transparent: options.transparent,
                    in_resize_border: false,
                    auto_resize_main: options.auto_resize_main,
                    corner_radius: options.corner_radius,
                    id_shifters,
                    emitted_ready_to_show: false,
                    pending_stabilization: false,
                    stencil_program: None,
                    stencil_vao: None,
                    u_stencil_size_loc: None,
                    u_stencil_radius_loc: None,
                    comp_program: None,
                    comp_program_oes: None,
                    #[cfg(target_os = "linux")]
                    sgsr_program: None,
                    #[cfg(target_os = "linux")]
                    sgsr_program_oes: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_size_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_radius_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_flip_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_texel_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_src_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_sharp_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_threshold_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_use_edge_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_oes_size_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_oes_radius_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_oes_flip_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_oes_texel_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_oes_src_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_oes_sharp_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_oes_threshold_loc: None,
                    #[cfg(target_os = "linux")]
                    u_sgsr_oes_use_edge_loc: None,
                    #[cfg(target_os = "linux")]
                    asgsr_program: None,
                    #[cfg(target_os = "linux")]
                    asgsr_program_oes: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_size_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_radius_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_flip_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_texel_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_src_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_var_floor_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_var_ceil_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_diag_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_dither_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_tangent_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_edge_sharp_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_noise_enable_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_noise_amp_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_frame_idx_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_size_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_radius_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_flip_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_texel_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_src_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_var_floor_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_var_ceil_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_diag_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_dither_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_tangent_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_edge_sharp_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_noise_enable_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_noise_amp_loc: None,
                    #[cfg(target_os = "linux")]
                    u_asgsr_oes_frame_idx_loc: None,
                    #[cfg(target_os = "linux")]
                    comp_vs: None,
                    #[cfg(target_os = "linux")]
                    fsr1_easu_program: None,
                    #[cfg(target_os = "linux")]
                    fsr1_easu_program_oes: None,
                    #[cfg(target_os = "linux")]
                    fsr1_rcas_program: None,
                    #[cfg(target_os = "linux")]
                    fsr1_locs: crate::gl::fsr1::Fsr1Locations::default(),
                    #[cfg(target_os = "linux")]
                    upscale_temp_fbo: None,
                    #[cfg(target_os = "linux")]
                    upscale_temp_tex: None,
                    #[cfg(target_os = "linux")]
                    upscale_temp_size: None,
                    #[cfg(target_os = "linux")]
                    anime4k_pipeline: None,
                    kawase_blur: None,
                    comp_vao: None,
                    comp_vbo: None,
                    u_comp_size_loc: None,
                    u_comp_radius_loc: None,
                    u_comp_flip_loc: None,
                    u_comp_oes_size_loc: None,
                    u_comp_oes_radius_loc: None,
                    u_comp_oes_flip_loc: None,
                    scene_fbo: None,
                    scene_tex: None,
                    scene_tex_size: None,
                    committed_layout: None,
                    active_window_size: winit::dpi::PhysicalSize::new(size.width, size.height),
                    committed_window_size: None,
                    last_presented_window_size: None,
                    active_select: None,
                    scrollbar_config,
                    trusted_origins: effective_trusted_origins,
                    monitor_refresh_rate_millihertz: monitor_refresh_rate_millihertz(&window),
                    refresh_rate_millihertz: monitor_refresh_rate_millihertz(&window),
                    os_focused: true,
                    os_occluded: false,
                    os_minimized: window.is_minimized().unwrap_or(false),
                    zero_size: size.width == 0 || size.height == 0,
                    layout_root,
                    layout_batch_depth: 0,
                    gutters: Vec::new(),
                    active_gutter_drag: None,
                    active_overlay_resize: None,
                    overlay_resize_hover: None,
                    pending_gutter_delta: None,
                    gutter_hover: None,
                    hover_pane_id: None,
                    game_mode: false,
                    #[cfg(target_os = "linux")]
                    host_hotkeys: std::collections::HashMap::new(),
                    #[cfg(target_os = "linux")]
                    host_hotkey_pressed: std::collections::HashSet::new(),
                    #[cfg(target_os = "linux")]
                    host_pointer_grabbed: false,
                    #[cfg(target_os = "linux")]
                    game_pointer_constraint_active: false,
                    #[cfg(target_os = "linux")]
                    game_cursor_hidden: false,
                    #[cfg(target_os = "linux")]
                    game_cursor: None,
                    #[cfg(target_os = "linux")]
                    last_overlay_pointer: None,
                    primary_game_pane: None,
                    last_stats_send: None,
                    force_scene_repaint: false,
                    #[cfg(target_os = "linux")]
                    nested_cursor: None,
                    #[cfg(target_os = "linux")]
                    nested_cursor_applied: false,
                    #[cfg(target_os = "linux")]
                    last_input_device: None,
                    #[cfg(target_os = "linux")]
                    nested_compositor: None,
                    #[cfg(target_os = "linux")]
                    wayland_input: None,
                    #[cfg(target_os = "linux")]
                    pacing_policy: crate::pacing::resolve_pacing_policy(),
                    #[cfg(target_os = "linux")]
                    pacing_policy_generation: 0,
                    #[cfg(target_os = "linux")]
                    overlay_dirty: false,
                    #[cfg(target_os = "linux")]
                    last_occluded_frame_done: None,
                    #[cfg(target_os = "linux")]
                    scene_ready_for_swap: false,
                    #[cfg(target_os = "linux")]
                    game_activity_probe: crate::gl::game_activity::GameActivityProbe::new(),
                    #[cfg(target_os = "linux")]
                    nest_capture_queue: crate::gl::nest_capture::NestCaptureQueue::default(),
                };

                instance.init_stencil_program();
                instance.init_composition_resources();

                instance.recalculate_layout(winit::dpi::PhysicalSize::new(size.width, size.height), hidpi_scale_factor_val);

                self.windows.insert(window_id.clone(), instance);
                self.winit_id_to_uuid.insert(winit_id, window_id.clone());

                if let Some(state) = APP_STATE.get() {
                    if let Ok(mut s) = state.lock() {
                        s.window_metadata.insert(window_id.clone(), WindowMetadata {
                            root_path: options.root.clone().map(PathBuf::from),
                            last_window_size: Some(size),
                        });

                    }
                }

                if options.visible {
                    window.set_visible(true);
                }
                window.request_redraw();

                // Gamescope X11 often drops coalesced request_redraw after the first
                // frames. Drive RedrawWindow + Wake from a side thread at refresh.
                #[cfg(target_os = "linux")]
                if gamescope_host {
                    start_gamescope_present_cadence(window_id.clone(), monitor_refresh_rate_millihertz(&window));
                }

                if let Some(state) = APP_STATE.get() {
                    if let Ok(s) = state.lock() {
                        if s.profiling {
                            eprintln!("[PROFILE] Window {} ready in {:?}", window_id, creation_start.elapsed());
                        }
                    }
                }

                let actual_size = window.inner_size();
                let actual_scale = window.scale_factor() as f32;
                if let Ok(msg) = rmp_serde::encode::to_vec(&serde_json::json!({
                    "event": "_internal-created",
                    "window_id": window_id,
                    "width": actual_size.width,
                    "height": actual_size.height,
                    "scale_factor": actual_scale,
                    "logicalWidth": actual_size.width as f32 / actual_scale,
                    "logicalHeight": actual_size.height as f32 / actual_scale,
                    "maximized": window.is_maximized()
                })) {
                    let mut wrapped = Vec::with_capacity(msg.len() + 1);
                    wrapped.push(MSG_TYPE_DATA);
                    wrapped.extend(msg);
                    self.callback.call((window_id.clone(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                }

                info!("Window created successfully: {}", window_id);
            },
            EngineCommand::Quit => {
                info!("Rust: [Teardown] Quit command received. Starting 1s safety watchdog.");
                // Start a watchdog immediately in case the event loop hangs during teardown
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(1000));
                    eprintln!("Rust: [Teardown] Watchdog timeout. Forcing fast exit.");
                    fast_exit(0);
                });
                event_loop.exit();
            },
            EngineCommand::IpcMessage(window_id, raw_bytes) => {
                // For singular messages (mostly from internal Rust sources),
                // we ensure the MSG_TYPE_DATA header is present so JS doesn't have to guess.
                let (msg_type, payload) = if !raw_bytes.is_empty() {
                    (raw_bytes[0], &raw_bytes[1..])
                } else {
                    (MSG_TYPE_DATA, &raw_bytes[..])
                };

                if msg_type == MSG_TYPE_CONTROL {
                    intercept_drag_regions(payload, window_id.clone());
                }

                if !raw_bytes.is_empty() && (raw_bytes[0] == MSG_TYPE_CONTROL || raw_bytes[0] == MSG_TYPE_DATA || raw_bytes[0] == 0x03 || raw_bytes[0] == b'{') {
                    self.callback.call((window_id, vec![raw_bytes.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                } else {
                    let mut wrapped = Vec::with_capacity(raw_bytes.len() + 1);
                    wrapped.push(MSG_TYPE_DATA);
                    wrapped.extend(raw_bytes);
                    self.callback.call((window_id, vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                }
            },
            EngineCommand::IpcMessages(window_id, messages) => {
                let mut processed_messages = Vec::with_capacity(messages.len());
                for raw_bytes in messages {
                    // Pre-process messages to intercept known internal Lotus commands.
                    // The 1-byte header allows us to skip O(N) scanning for almost all messages.
                    let (msg_type, payload) = if raw_bytes.len() > 0 {
                        (raw_bytes[0], &raw_bytes[1..])
                    } else {
                        (MSG_TYPE_DATA, &raw_bytes[..])
                    };

                    info!("Rust: Processing IPC message from {}. Type: 0x{:02x}, Payload len: {}", window_id, msg_type, payload.len());

                    if msg_type == MSG_TYPE_CONTROL {
                        intercept_drag_regions(payload, window_id.clone());
                    }

                    // Forward the raw bytes (including the 1-byte header) to Node.js.
                    // This allows JS to handle both standard and chunked (0x03) messages.
                    processed_messages.push(raw_bytes.into());
                }
                
                if !processed_messages.is_empty() {
                    self.callback.call((window_id, processed_messages), ThreadsafeFunctionCallMode::NonBlocking);
                }
            },
            EngineCommand::LoadUrl(window_id, pane_id, url) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    let pid = if pane_id == "main" && !instance.panes.contains_key("main") {
                        &instance.primary_pane_id
                    } else {
                        &pane_id
                    };
                    
                    if let Some(pane) = instance.panes.get(pid) {
                        if let Ok(u) = url::Url::parse(&url) {
                            pane.webview.load(u);
                        }
                    }
                }
            },
            EngineCommand::Resize(window_id, size) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    let _ = instance.window.request_inner_size(size);
                    instance.rendering_context.resize(size);
                }
            },
            EngineCommand::SetPosition(window_id, position) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    instance.window.set_outer_position(position);
                }
            },
            EngineCommand::SetAlwaysOnTop(window_id, flag) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    platform::set_always_on_top(&instance.window, flag);
                }
            },
            EngineCommand::RequestAttention(window_id) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    platform::request_attention(&instance.window);
                }
            },
            EngineCommand::SetTitle(window_id, title) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    instance.window.set_title(&title);
                }
            },
            EngineCommand::CloseWindow(window_id) => {
                self.winit_id_to_uuid.retain(|_, v| v != &window_id);
                if let Some(mut instance) = self.windows.remove(&window_id) {
                    #[cfg(target_os = "linux")]
                    nest_teardown_window(&mut instance);
                }
                // Clean up per-window metadata so long-running apps don't leak.
                if let Some(state) = APP_STATE.get() {
                    if let Ok(mut s) = state.lock() {
                        s.window_metadata.remove(&window_id);
                        s.window_start_times.remove(&window_id);
                    }
                }
                // Drop any buffered outgoing frames for this window.
                if let Some(p) = WS_PENDING.get() { p.remove(&window_id); }
                info!("Closed window: {}", window_id);

                let mut close_msg = Vec::new();
                if rmp_serde::encode::write(&mut close_msg, &serde_json::json!({"event": "window-closed", "window_id": window_id})).is_ok() {
                    let mut wrapped = Vec::with_capacity(close_msg.len() + 1);
                    wrapped.push(MSG_TYPE_DATA);
                    wrapped.extend(close_msg);
                    self.callback.call((window_id.clone(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                }

                if self.windows.is_empty() {
                    info!("Rust: Last window closed via CloseWindow command, exiting event loop");
                    std::thread::spawn(|| {
                        std::thread::sleep(std::time::Duration::from_millis(1000));
                        fast_exit(0);
                    });
                    event_loop.exit();
                }
            },
            EngineCommand::SetDecorations(window_id, decorations) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    instance.window.set_decorations(decorations);
                }
            },
            EngineCommand::ExecuteScript(window_id, pane_id, script) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    let pid = if pane_id == "main" && !instance.panes.contains_key("main") {
                        instance.primary_pane_id.clone()
                    } else {
                        pane_id.clone()
                    };

                    if let Some(pane) = instance.panes.get(&pid) {
                        // Hot path (pad Nav / chrome / per-frame telemetry) — keep off
                        // info to avoid log I/O lag.
                        log::debug!(
                            "Rust: [IPC] ExecuteScript window='{}' pane='{}' len={}",
                            window_id,
                            pid,
                            script.len()
                        );
                        pane.webview.evaluate_javascript(&script, |_| {});
                    } else {
                        warn!("Rust: ExecuteScript failed - pane '{}' not found in window '{}'", pid, window_id);
                    }
                    // Do not spin or request_redraw here — perf-hud stats alone can be
                    // 60–120 ExecuteScripts/sec; each spin+redraw starved RedrawRequested
                    // inside winit's user-event drain (1–2s freeze then snap). Queue the
                    // script and mark dirty; about_to_wait spins once and wakes paint.
                    #[cfg(target_os = "linux")]
                    {
                        instance.overlay_dirty = true;
                    }
                    #[cfg(not(target_os = "linux"))]
                    if window_is_viewable(instance) {
                        instance.window.request_redraw();
                    }
                }
            },            EngineCommand::ShowWindow(window_id) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    instance.window.set_visible(true);
                    #[cfg(target_os = "linux")]
                    {
                        // surfman set_window() asserts (EGL_NO_SURFACE) under gamescope
                        // Xwayland — never rebuild the widget surface that way. Just map,
                        // resize the bound surface to the root, tag, and keep presenting.
                        if is_gamescope_session() {
                            if let Some((rw, rh)) = x11_root_size(&gamescope_x11_display()) {
                                if rw > 1 && rh > 1 {
                                    let size = winit::dpi::PhysicalSize::new(rw, rh);
                                    let _ = instance.window.request_inner_size(size);
                                    instance.rendering_context.resize(size);
                                    let _ = instance.rendering_context.make_current();
                                    // Present path re-applies policy; keep 0 here so a
                                    // sync resize present cannot wedge the 2-buffer ring.
                                    nest_set_egl_swap_interval(0);
                                    nest_host_diag(&format!(
                                        "gamescope show: resized bound surface to root {}x{}",
                                        rw, rh
                                    ));
                                }
                            }
                        }
                        tag_window_for_gamescope(&instance.window);
                    }
                    instance.window.request_redraw();
                }
            },
            EngineCommand::HideWindow(window_id) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    instance.window.set_visible(false);
                }
            },
            EngineCommand::UpdateDragRegions(window_id, pane_id, drag_regions, no_drag_regions) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        pane.drag_regions = drag_regions;
                        pane.no_drag_regions = no_drag_regions;
                    }
                }
            },
            EngineCommand::MinimizeWindow(window_id) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    instance.window.set_minimized(true);
                }
            },
            EngineCommand::UnminimizeWindow(window_id) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    instance.window.set_minimized(false);
                }
            },
            EngineCommand::MaximizeWindow(window_id) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    instance.window.set_maximized(true);
                }
            },
            EngineCommand::UnmaximizeWindow(window_id) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    instance.window.set_maximized(false);
                }
            },
            EngineCommand::FocusWindow(window_id) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    instance.window.focus_window();
                }
            },
            EngineCommand::AnimatingChanged(window_id, pane_id, animating) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        pane.animating = animating;
                        trace!("Rust: Window {} Pane {} animating={}", window_id, pane_id, animating);
                        // Servo notes that animation ticks are driven by repaint; if we
                        // miss a notify after resize the loop stalls until an external wake.
                        if animating && window_is_viewable(instance) {
                            #[cfg(target_os = "linux")]
                            if crate::pacing::defer_overlay_servo_wake(instance) {
                                instance.overlay_dirty = true;
                            } else {
                                instance.window.request_redraw();
                            }
                            #[cfg(not(target_os = "linux"))]
                            instance.window.request_redraw();
                        }
                    }
                }
            },
            EngineCommand::NewFrameReady(window_id, pane_id) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        trace!("Rust: [Lifecycle] EngineCommand::NewFrameReady for window {} pane {}", window_id, pane_id);

                        // Queue-of-1: keep ready_to_repaint false until RedrawRequested
                        // paints. Re-arming here + spin_event_loop livelocks the user-event
                        // drain under gamescope cadence (never reaches present #2).
                        pane.current_servo_size = pane.requested_servo_size;
                        pane.ready_frame_size = Some(pane.current_servo_size);
                        pane.needs_repaint = true;
                        pane.needs_repaint_since.get_or_insert_with(std::time::Instant::now);

                        let was_first_frame = !pane.first_frame_painted;
                        if was_first_frame {
                            pane.first_frame_painted_time = Some(std::time::Instant::now());
                        }
                        pane.first_frame_painted = true;
                        pane.is_dirty = false;

                        // LOCK STEP: Do not dispatch webview.resize here!
                        // RedrawRequested will paint this frame into the GPU FBO, flip layout, and present.
                        // Only after presentation is complete will the next queued resize step be dispatched.
                        // Guard B: in game input mode + GameActive, piggyback on the
                        // next game present. Overlay/edit must wake immediately —
                        // otherwise shell/plugin UI lags 1–2s while the nest still commits.
                        #[cfg(target_os = "linux")]
                        let defer_wake = crate::pacing::defer_overlay_servo_wake(instance);
                        #[cfg(not(target_os = "linux"))]
                        let defer_wake = false;
                        if defer_wake {
                            #[cfg(target_os = "linux")]
                            {
                                instance.overlay_dirty = true;
                            }
                        } else {
                            instance.window.request_redraw();
                        }

                        // AGGREGATION FIX: Only emit when all visible panes have painted
                        if !instance.emitted_ready_to_show {
                                let all_ready = instance.panes.values().all(|p| !p.pending_visible || p.first_frame_painted);

                                if all_ready {
                                    instance.emitted_ready_to_show = true;

                                    if let Ok(msg) = rmp_serde::encode::to_vec(&serde_json::json!({
                                        "event": "ready-to-show",
                                        "window_id": window_id,
                                        "pane_id": pane_id
                                    })) {
                                        let mut wrapped = Vec::with_capacity(msg.len() + 1);
                                        wrapped.push(MSG_TYPE_DATA);
                                        wrapped.extend(msg);
                                        self.callback.call((window_id.clone(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                                    }
                                }
                            }
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::NestedCursor {
                window_id,
                cursor,
                from_primary,
            } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if from_primary {
                        // Snapshot game shoes. Overlay must not paint these onto the host.
                        nest_record_game_cursor(instance, &cursor);
                        if instance.game_mode {
                            nest_wear_game_pointer_shoes(instance, Some(event_loop));
                        }
                    } else if !instance.game_mode
                        && instance.overlay_resize_hover.is_none()
                        && instance.active_overlay_resize.is_none()
                    {
                        nest_paint_host_cursor(instance, event_loop, &cursor);
                    }
                }
            }
            #[cfg(target_os = "linux")]
            EngineCommand::NestedPointerLock { window_id, active } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    // Lock shoe is independent of cursor visual (OW: custom under
                    // load lock, then hide for match). Host grab only in game mode.
                    instance.game_pointer_constraint_active = active;
                    if instance.game_mode {
                        nest_wear_game_pointer_shoes(instance, Some(event_loop));
                    }
                }
            }
            EngineCommand::RedrawWindow(window_id) => {
                #[cfg(target_os = "linux")]
                {
                    // Do not clear NESTED_REDRAW_PENDING here — RedrawRequested clears
                    // after present so mid-frame commits stay coalesced.
                    GAMESCOPE_CADENCE_PENDING.store(false, Ordering::SeqCst);
                }
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    sync_minimized_from_os(instance);
                    apply_refresh_policy(instance);
                    // FramePublished → requestRedraw must not wake the compositor when
                    // hidden: skipping RedrawRequested without present busy-spins Wayland.
                    if window_is_viewable(instance) {
                        instance.window.request_redraw();
                    }
                }
            },
            EngineCommand::SetMinInnerSize(window_id, size) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    instance.window.set_min_inner_size(size);
                }
            },
            EngineCommand::SetMaxInnerSize(window_id, size) => {
                if let Some(instance) = self.windows.get(&window_id) {
                    instance.window.set_max_inner_size(size);
                }
            },
            EngineCommand::CreatePane(window_id, pane_id, url, rect, z_index, anchor, dock_order, visible, preload_script) => {
                let servo = self.ensure_servo().clone();
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if pane_id == "main" {
                        instance.auto_resize_main = false;
                    }

                    let ready_to_repaint = Arc::new(AtomicBool::new(true));
                    let delegate = Rc::new(LotusPaneDelegate {
                        window: instance.window.clone(),
                        window_id: window_id.clone(),
                        pane_id: pane_id.clone(),
                        proxy: self.proxy.clone(),
                        ready_to_repaint: ready_to_repaint.clone(),
                    });                    
                    let hidpi_scale_factor_val = instance.window.scale_factor() as f32;
                    let hidpi_scale_factor = Scale::<f32, DeviceIndependentPixel, DevicePixel>::new(hidpi_scale_factor_val);
                    
                    let user_content_manager = Rc::new(UserContentManager::new(&servo));
                    
                    let (msgpackr_source, port, token) = if let Some(state) = APP_STATE.get() {
                        if let Ok(s) = state.lock() {
                            (s.msgpackr_source.clone(), s.ipc_server_port, s.ipc_server_token.clone())
                        } else {
                            ("".to_string(), 0, "".to_string())
                        }
                    } else {
                        ("".to_string(), 0, "".to_string())
                    };

                    let origins_json = serde_json::to_string(&instance.trusted_origins)
                        .unwrap_or_else(|_| "[\"lotus-resource://localhost\"]".to_string());

                    let env_preload = std::env::var("LOTUS_SERVO_PRELOAD_SCRIPT").ok();
                    let eff_preload = preload_script
                        .as_deref()
                        .or(env_preload.as_deref());
                    populate_track1_ucm(&user_content_manager, &PaneScriptEnv {
                        role: classify_pane_role(&pane_id, false),
                        msgpackr_source: msgpackr_source.as_str(),
                        origins_json: &origins_json,
                        port,
                        token: &token,
                        window_id: &window_id,
                        pane_id: &pane_id,
                        theme: None,
                        scrollbar: Some(&instance.scrollbar_config),
                        preload_script: eff_preload,
                    });

                    let servo_size = ServoPhysicalSize::new(
                        (rect.size.width * hidpi_scale_factor_val).round() as u32,
                        (rect.size.height * hidpi_scale_factor_val).round() as u32
                    );
                    // OpenGL requires at least 1x1 for framebuffer completeness
                    let servo_size = ServoPhysicalSize::new(
                        servo_size.width.max(1),
                        servo_size.height.max(1)
                    );
                    let offscreen_ctx = Rc::new(crate::gl::LotusPaneContext::new(
                        instance.rendering_context.clone(),
                        servo_size,
                    ));

                    let mut webview_builder = WebViewBuilder::new(&servo, offscreen_ctx.clone())
                        .delegate(delegate)
                        .hidpi_scale_factor(hidpi_scale_factor)
                        .user_content_manager(user_content_manager);

                    // Force unique ID by keeping a shifter alive
                    let shifter = WebViewBuilder::new(&servo, instance.rendering_context.clone()).build();
                    let shifter_count = WEBVIEW_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    info!("Rust: Created Shifter WebView #{}", shifter_count);
                    instance.id_shifters.push(shifter);

                    if let Ok(u) = url::Url::parse(&url) {
                        webview_builder = webview_builder.url(u);
                    }

                    let webview = webview_builder.build();
                    let count = WEBVIEW_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    info!("Rust: Created additional WebView #{} for pane '{}'", count, pane_id);
                    
                    let pane = PaneInstance {
                        id: pane_id.clone(),
                        webview,
                        rect,
                        last_notified_rect: None,
                        last_physical_rect: euclid::default::Rect::new(
                            euclid::default::Point2D::new(0, 0),
                            euclid::default::Size2D::new(servo_size.width as i32, servo_size.height as i32)
                        ),
                        z_index,
                        anchor,
                        dock_order,
                        animating: false,
                        is_dirty: true,
                        needs_repaint: false,
                        needs_repaint_since: None,
                        is_visible: false,
                        pointer_passthrough: false,
                        backdrop_blur: None,
                        drag_regions: Vec::new(),

                        no_drag_regions: Vec::new(),
                        offscreen_ctx,
                        servo_busy: false,
                        pending_servo_size: None,
                        requested_servo_size: servo_size,
                        current_servo_size: servo_size,
                        ready_to_repaint,
                        ready_frame_size: None,
                        first_frame_painted: false,
                        first_frame_painted_time: None,
                        pending_physical_rect: None,
                        is_resizing: false,
                        pending_visible: visible,
                        ghost_tex: None,
                        ghost_tex_size: None,
                        ghost_valid: false,
                        frame_seq: 0,
                        last_presented_seq: 0,
                        is_remote: false,
                        remote_input_fd: None,
                        resize_generation: 0,
                        under_crash_cover: false,
                        await_host_composited_frame: false,
                        #[cfg(target_os = "linux")]
                        external_surface_slot: None,
                        #[cfg(target_os = "linux")]
                        external_wayland_server: None,
                        #[cfg(target_os = "linux")]
                        external_wayland_input: None,
                        #[cfg(target_os = "linux")]
                        external_child_pid: None,
                        #[cfg(target_os = "linux")]
                        external_session_tag: None,
                        #[cfg(target_os = "linux")]
                        external_follow_dock: false,
                        #[cfg(target_os = "linux")]
                        external_client_upscale_sgsr: false,
                        overlay_resize: None,
                        keep_alive_when_hidden: false,
                        game_mode_touch: false,
                    };
                    let fixed = match anchor {
                        PaneAnchor::Left | PaneAnchor::Right => rect.size.width,
                        PaneAnchor::Top | PaneAnchor::Bottom => rect.size.height,
                        _ => 0.0,
                    };
                    crate::layout::ensure_dock_leaf(
                        &mut instance.layout_root,
                        &pane_id,
                        anchor,
                        fixed,
                        dock_order as usize,
                    );
                    instance.panes.insert(pane_id, pane);
                    let physical_size = instance.window.inner_size();
                    let scale_factor = instance.window.scale_factor() as f32;
                    instance.recalculate_layout(physical_size, scale_factor);
                    instance.window.request_redraw();
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::CreateRemotePane {
                window_id,
                pane_id,
                ro_fd,
                shm_size,
                ack_rw_fd,
                rect,
                z_index,
                anchor,
                dock_order,
                visible,
                max_shm_width,
                max_shm_height,
            } => {
                let servo = self.ensure_servo().clone();
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if pane_id == "main" {
                        instance.auto_resize_main = false;
                    }

                    let hidpi_scale_factor_val = instance.window.scale_factor() as f32;
                    let width = (rect.size.width * hidpi_scale_factor_val).round() as u32;
                    let height = (rect.size.height * hidpi_scale_factor_val).round() as u32;
                    let servo_size = ServoPhysicalSize::new(width.max(1), height.max(1));
                    let offscreen_ctx = Rc::new(crate::gl::LotusPaneContext::new(
                        instance.rendering_context.clone(),
                        servo_size,
                    ));

                    let dummy_webview = WebViewBuilder::new(&servo, offscreen_ctx.clone()).build();

                    let pane = PaneInstance {
                        id: pane_id.clone(),
                        webview: dummy_webview,
                        rect,
                        last_notified_rect: None,
                        last_physical_rect: euclid::default::Rect::new(
                            euclid::default::Point2D::new((rect.origin.x * hidpi_scale_factor_val).round() as i32, (rect.origin.y * hidpi_scale_factor_val).round() as i32),
                            euclid::default::Size2D::new(servo_size.width as i32, servo_size.height as i32),
                        ),
                        z_index,
                        anchor,
                        dock_order,
                        animating: false,
                        is_dirty: true,
                        // Remotes never take the local paint path; leave needs_repaint
                        // false so lock-step dispatch is not permanently blocked.
                        needs_repaint: false,
                        needs_repaint_since: None,
                        is_visible: visible,
                        pointer_passthrough: false,
                        backdrop_blur: None,
                        drag_regions: Vec::new(),
                        no_drag_regions: Vec::new(),
                        offscreen_ctx,
                        servo_busy: false,
                        pending_servo_size: None,
                        requested_servo_size: servo_size,
                        current_servo_size: ServoPhysicalSize::new(0, 0),
                        ready_to_repaint: Arc::new(AtomicBool::new(true)),
                        ready_frame_size: None,
                        // Wait for first matching SHM frame via lock-step (same as locals).
                        first_frame_painted: false,
                        first_frame_painted_time: None,
                        pending_physical_rect: None,
                        is_resizing: false,
                        pending_visible: visible,
                        ghost_tex: None,
                        ghost_tex_size: None,
                        ghost_valid: false,
                        frame_seq: 0,
                        last_presented_seq: 0,
                        is_remote: true,
                        remote_input_fd: None,
                        resize_generation: 0,
                        under_crash_cover: false,
                        await_host_composited_frame: false,
                        #[cfg(target_os = "linux")]
                        external_surface_slot: None,
                        #[cfg(target_os = "linux")]
                        external_wayland_server: None,
                        #[cfg(target_os = "linux")]
                        external_wayland_input: None,
                        #[cfg(target_os = "linux")]
                        external_child_pid: None,
                        #[cfg(target_os = "linux")]
                        external_session_tag: None,
                        #[cfg(target_os = "linux")]
                        external_follow_dock: false,
                        #[cfg(target_os = "linux")]
                        external_client_upscale_sgsr: false,
                        overlay_resize: None,
                        keep_alive_when_hidden: false,
                        game_mode_touch: false,
                    };
                    let fixed = match anchor {
                        PaneAnchor::Left | PaneAnchor::Right => rect.size.width,
                        PaneAnchor::Top | PaneAnchor::Bottom => rect.size.height,
                        _ => 0.0,
                    };
                    crate::layout::ensure_dock_leaf(
                        &mut instance.layout_root,
                        &pane_id,
                        anchor,
                        fixed,
                        dock_order as usize,
                    );
                    instance.panes.insert(pane_id, pane);
                    let physical_size = instance.window.inner_size();
                    let scale_factor = instance.window.scale_factor() as f32;
                    instance.recalculate_layout(physical_size, scale_factor);
                    instance.window.request_redraw();
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::CreateExternalAppPane {
                window_id,
                pane_id,
                command,
                args,
                rect,
                z_index,
                anchor,
                dock_order,
                visible,
                dbus_notifications,
                dbus_notification_apps,
                env: mut child_env,
                follow_dock,
                client_width,
                client_height,
                client_upscale_sgsr,
                resize_edges,
                resize_anchor,
                resize_min_w,
                resize_min_h,
                resize_max_w,
                resize_max_h,
                match_app_id,
                keep_alive_when_hidden,
                game_mode_touch,
                media_role,
                application_id,
            } => {
                let servo = self.ensure_servo().clone();
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if pane_id == "main" {
                        instance.auto_resize_main = false;
                    }

                    // First external app created is designated the Base Game
                    let is_primary = instance.primary_game_pane.is_none();
                    if is_primary {
                        instance.primary_game_pane = Some(pane_id.clone());
                        info!("[lotus-nest] designated primary base game pane: '{}'", pane_id);
                    }

                    // Host-bus Notify → atrium toast (Discord etc.). Primary game skips.
                    if !is_primary {
                        let mode = crate::dbus_notify::NotifyMode::parse(&dbus_notifications);
                        crate::dbus_notify::register_external_notify(
                            &window_id,
                            mode,
                            &dbus_notification_apps,
                            Some(&pane_id),
                        );
                    }

                    let hidpi_scale_factor_val = instance.window.scale_factor() as f32;
                    let width = (rect.size.width * hidpi_scale_factor_val).round() as u32;
                    let height = (rect.size.height * hidpi_scale_factor_val).round() as u32;
                    let servo_size = ServoPhysicalSize::new(width.max(1), height.max(1));
                    // External panes render via Wayland/DMA-BUF, never via Servo FBOs.
                    // Keep a 1x1 dummy context so we don't waste ~15 MB VRAM per pane.
                    let offscreen_ctx = Rc::new(crate::gl::LotusPaneContext::new(
                        instance.rendering_context.clone(),
                        ServoPhysicalSize::new(1, 1),
                    ));
                    let dummy_webview = WebViewBuilder::new(&servo, offscreen_ctx.clone()).build();

                    let (wayland_server, wayland_input_handle) =
                        if let Some(ref ws) = instance.nested_compositor {
                            let h = instance
                                .wayland_input
                                .clone()
                                .unwrap_or_else(|| ws.lock().input_handle());
                            instance.wayland_input = Some(h.clone());
                            (ws.clone(), h)
                        } else {
                            // Fixed nested output size (game render res), independent of pane layout —
                            // same idea as gamescope -W/-H. Buffer is letterboxed into the pane.
                            let (out_w, out_h) = crate::wayland::nest_game_output_size();
                            let refresh_mhz = instance.refresh_rate_millihertz.max(1);
                            match crate::wayland::LotusWaylandServer::start(
                                window_id.clone(),
                                out_w,
                                out_h,
                                refresh_mhz,
                            ) {
                                Ok(s) => {
                                    let h = s.input_handle();
                                    s.set_pacing_policy(instance.pacing_policy);
                                    instance.pacing_policy = crate::pacing::resolve_pacing_policy();
                                    s.set_pacing_policy(instance.pacing_policy);
                                    let arc = Arc::new(parking_lot::Mutex::new(s));
                                    instance.nested_compositor = Some(arc.clone());
                                    instance.wayland_input = Some(h.clone());
                                    crate::evdev_mouse::ensure_started(h.clone());
                                    if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                                        crate::evdev_touch::ensure_started(
                                            window_id.clone(),
                                            proxy.clone(),
                                        );
                                    }
                                    nest_sync_evdev_touch_capture(instance);
                                    // Backup display clock if WaitUntil is dropped (esp. X11/gamescope).
                                    start_gamescope_present_cadence(
                                        window_id.clone(),
                                        instance.refresh_rate_millihertz.max(1),
                                    );
                                    (arc, h)
                                }
                                Err(e) => {
                                    error!("[lotus-nest] failed to start nested Wayland server: {}", e);
                                    return;
                                }
                            }
                        };

                    let surface_slot = Arc::new(parking_lot::Mutex::new(crate::wayland::ExternalSurfaceSlot::default()));

                    let overlay_follow = follow_dock && !is_primary;
                    let configured_client = if overlay_follow || is_primary {
                        None
                    } else {
                        Some((
                            client_width.unwrap_or(width).max(32),
                            client_height.unwrap_or(height).max(32),
                        ))
                    };
                    let overlay_resize = crate::overlay_resize::OverlayResizePolicy::from_parts(
                        resize_edges,
                        resize_anchor,
                        resize_min_w,
                        resize_min_h,
                        resize_max_w,
                        resize_max_h,
                    );
                    let pane_socket_name = wayland_server.lock().register_pane(
                        pane_id.clone(),
                        is_primary,
                        follow_dock,
                        configured_client,
                        (width, height),
                        surface_slot.clone(),
                        None,
                        match_app_id,
                        keep_alive_when_hidden,
                    );

                    // Populate PipeWire / Pulse audio tags when requested.
                    let mut pw_parts: Vec<String> = Vec::new();
                    if let Some(ref role) = media_role {
                        let r = role.trim();
                        if !r.is_empty() {
                            child_env
                                .entry("PULSE_PROP_media.role".to_string())
                                .or_insert_with(|| r.to_string());
                            pw_parts.push(format!("media.role = \"{}\"", r.replace('"', "")));
                        }
                    }
                    if let Some(ref app_id) = application_id {
                        let a = app_id.trim();
                        if !a.is_empty() {
                            child_env
                                .entry("PULSE_PROP_application.id".to_string())
                                .or_insert_with(|| a.to_string());
                            pw_parts.push(format!("application.id = \"{}\"", a.replace('"', "")));
                        }
                    }
                    if !pw_parts.is_empty() {
                        child_env
                            .entry("PIPEWIRE_PROPS".to_string())
                            .or_insert_with(|| format!("{{ {} }}", pw_parts.join(", ")));
                    }

                    let mut child_pid: Option<u32> = None;
                    static EXTERNAL_SESSION_SEQ: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(1);
                    let session_tag = format!(
                        "{}-{}-{}",
                        std::process::id(),
                        pane_id,
                        EXTERNAL_SESSION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    );
                    if !command.trim().is_empty() {
                        let isolated_runtime = wayland_server.lock().runtime_dir.clone();
                        let wayland_display = pane_socket_name;
                        // Poll Xwayland readiness without holding the server mutex across
                        // sleeps — otherwise pump_frames cannot import DMA-BUFs.
                        let x11_display = {
                            let start = Instant::now();
                            let timeout = Duration::from_secs(8);
                            let mut got = None;
                            while start.elapsed() < timeout {
                                if let Some(d) = wayland_server.lock().get_x11_display() {
                                    got = Some(d);
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            got
                        };

                        let nested_wl_abs = isolated_runtime.join(&wayland_display);
                        let is_flatpak = command == "flatpak";
                        let wayland_client = is_flatpak || !is_primary;
                        let mut host_wl_symlinked = false;
                        let mut effective_wl_display = wayland_display.clone();

                        if let Ok(host_runtime) = std::env::var("XDG_RUNTIME_DIR") {
                            let host_dir = std::path::PathBuf::from(&host_runtime);
                            let child_wl_name = if is_primary {
                                format!(
                                    "wayland-nest-{}",
                                    isolated_runtime
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("session")
                                )
                            } else {
                                wayland_display.clone()
                            };
                            let link_path = host_dir.join(&child_wl_name);
                            let _ = std::fs::remove_file(&link_path);
                            if let Err(e) = std::os::unix::fs::symlink(&nested_wl_abs, &link_path) {
                                warn!(
                                    "[lotus-nest] failed to symlink nested Wayland into host runtime: {}",
                                    e
                                );
                            } else {
                                debug!(
                                    "[lotus-nest] nested Wayland exposed to host runtime as {}",
                                    child_wl_name
                                );
                                host_wl_symlinked = true;
                                effective_wl_display = child_wl_name;
                            }
                        }

                        let mut effective_args = args.clone();
                        if is_flatpak {
                            if let Some(pos) = effective_args.iter().position(|a| a == "run") {
                                let mut to_insert = Vec::new();
                                // Note: Do NOT use --nosocket=wayland or --nosocket=x11 as Flatpak's runner
                                // forcefully unsets WAYLAND_DISPLAY and DISPLAY in the sandbox when those are present.
                                // Keep the host XDG_RUNTIME_DIR whenever possible so D-Bus, portals, PipeWire,
                                // and org.freedesktop.secrets (keyring/cookie decryption) work in Game Mode;
                                // WAYLAND_DISPLAY is isolated via the symlinked per-pane socket.
                                to_insert.push(format!("--filesystem={}", isolated_runtime.display()));
                                if !host_wl_symlinked {
                                    to_insert.push(format!("--env=XDG_RUNTIME_DIR={}", isolated_runtime.display()));
                                }
                                to_insert.push(format!("--env=WAYLAND_DISPLAY={}", effective_wl_display));
                                to_insert.push(format!("--env=LOTUS_NEST_SESSION={}", session_tag));
                                if let Some(d) = x11_display {
                                    to_insert.push(format!("--env=DISPLAY=:{}", d));
                                }
                                for (k, v) in &child_env {
                                    if k.starts_with("PULSE_PROP_") || k == "PIPEWIRE_PROPS" {
                                        to_insert.push(format!("--env={}={}", k, v));
                                    }
                                }
                                to_insert.push("--filesystem=/tmp".to_string());

                                for arg in to_insert.into_iter().rev() {
                                    if !effective_args.contains(&arg) {
                                        effective_args.insert(pos + 1, arg);
                                    }
                                }
                            }
                        }

                        let mut cmd = std::process::Command::new(&command);
                        cmd.args(&effective_args);
                        cmd.env("LOTUS_NEST_SESSION", &session_tag);
                        // Spawn-env bag (e.g. DISCORDO_TOKEN) — never put secrets on argv.
                        for (k, v) in &child_env {
                            cmd.env(k, v);
                        }
                        // Own process group so teardown can SIGTERM/SIGKILL the whole tree
                        // (Proton → wineserver → game), not just the launcher PID, plus
                        // PDEATHSIG so a hard host death also signals the child.
                        #[cfg(unix)]
                        {
                            use std::os::unix::process::CommandExt;
                            unsafe {
                                cmd.pre_exec(|| {
                                    let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                                    if libc::setpgid(0, 0) != 0 {
                                        return Err(std::io::Error::last_os_error());
                                    }
                                    Ok(())
                                });
                            }
                        }

                        let log_path = format!("/tmp/lotus-nest-child-{}.log", pane_id);
                        if let Ok(file) = std::fs::File::create(&log_path) {
                            if let Ok(err_file) = file.try_clone() {
                                cmd.stdout(file);
                                cmd.stderr(err_file);
                            }
                        }

                        if is_flatpak && !host_wl_symlinked {
                            if let Some(app_id) = extract_flatpak_app_id(&effective_args) {
                                if let Ok(host_runtime) = std::env::var("XDG_RUNTIME_DIR") {
                                    bridge_flatpak_discord_ipc(
                                        app_id,
                                        std::path::Path::new(&host_runtime),
                                        &isolated_runtime,
                                    );
                                }
                            }
                        }
                        if host_wl_symlinked {
                            cmd.env("WAYLAND_DISPLAY", &effective_wl_display);
                        } else {
                            cmd.env("WAYLAND_DISPLAY", nested_wl_abs.as_os_str());
                        }
                        cmd.env_remove("WAYLAND_SOCKET");
                        // Nested compositor (gamescope-shaped): Proton/Wine speak X11 into
                        // *our* Xwayland. Outer gamescope only sees atrium's host window on
                        // STEAM_GAME_DISPLAY_0 (:1). Never launch the game onto :1 directly.
                        if let Some(d) = x11_display {
                            if wayland_client {
                                if is_flatpak {
                                    info!(
                                        "[lotus-nest] nested Xwayland ready — flatpak child DISPLAY=:{} \
                                         and WAYLAND_DISPLAY={} (host stays on gamescope game display)",
                                        d, wayland_display
                                    );
                                    cmd.env("DISPLAY", format!(":{}", d));
                                } else {
                                    info!(
                                        "[lotus-nest] pane '{}' on nested Wayland ({})",
                                        pane_id, wayland_display
                                    );
                                    // DISPLAY set would let GTK/Qt open an X11 window, and
                                    // every X11 window is assigned to the primary pane.
                                    cmd.env_remove("DISPLAY");
                                }
                                cmd.env("SDL_VIDEODRIVER", "wayland");
                                cmd.env("QT_QPA_PLATFORM", "wayland");
                                cmd.env("GDK_BACKEND", "wayland");
                                cmd.env_remove("PROTON_ENABLE_WAYLAND");
                                sanitize_nested_gamescope_env(&mut cmd, false);
                            } else {
                                info!(
                                    "[lotus-nest] nested Xwayland ready — child DISPLAY=:{} \
                                     (host stays on gamescope game display)",
                                    d
                                );
                                cmd.env("DISPLAY", format!(":{}", d));
                                // Nested X11 only — leave Steam/Proton/Pulse env alone
                                // (STEAM_COMPAT_*, SteamAppId, audio, etc. inherit).
                                cmd.env_remove("WAYLAND_DISPLAY");
                                cmd.env("SDL_VIDEODRIVER", "x11");
                                cmd.env("QT_QPA_PLATFORM", "xcb");
                                cmd.env("GDK_BACKEND", "x11");
                                cmd.env_remove("PROTON_ENABLE_WAYLAND");
                                // Restore Steam overlay preload only for the primary game pane.
                                sanitize_nested_gamescope_env(&mut cmd, is_primary);
                            }
                        } else {
                            warn!(
                                "[lotus-nest] nested Xwayland not ready in time — \
                                 falling back to Wayland-only child (Proton may fail)"
                            );
                            cmd.env_remove("DISPLAY");
                            cmd.env("SDL_VIDEODRIVER", "wayland");
                            cmd.env("QT_QPA_PLATFORM", "wayland");
                            cmd.env("GDK_BACKEND", "wayland");
                            if !is_flatpak {
                                cmd.env("PROTON_ENABLE_WAYLAND", "1");
                                sanitize_nested_gamescope_env(&mut cmd, is_primary);
                            } else {
                                sanitize_nested_gamescope_env(&mut cmd, false);
                            }
                        }

                        match cmd.spawn() {
                            Ok(mut child) => {
                                let pid = child.id();
                                info!("[lotus-nest] spawned '{}' with PID {}", command, pid);
                                child_pid = Some(pid);
                                let exit_tracker = {
                                    let srv = wayland_server.lock();
                                    srv.update_pane_pid(&pane_id, pid);
                                    let tracker = srv.exit_tracker();
                                    if is_primary {
                                        tracker.set_primary_group_alive(true);
                                    }
                                    tracker
                                };
                                // Reap exit; if the primary game tree dies AND zero managed base
                                // surfaces remain after the 1.5s grace window, tear down atrium.
                                let exit_window_id = window_id.clone();
                                let exit_pane_id = pane_id.clone();
                                let close_on_exit = is_primary;
                                let spawned_at = Instant::now();
                                let _ = std::thread::Builder::new()
                                    .name(format!("lotus-wait-{}", pid))
                                    .spawn(move || {
                                        // Steam's launch wrapper can exit as soon as it hands off.
                                        // Stay up for that. If Proton was in the process group,
                                        // wait until the group is gone, then check base surfaces + grace.
                                        let pgid = pid as i32;
                                        let mut direct = Some(child);
                                        let mut status = None;
                                        loop {
                                            if let Some(ch) = direct.as_mut() {
                                                match ch.try_wait() {
                                                    Ok(Some(st)) => {
                                                        status = Some(st);
                                                        direct = None;
                                                    }
                                                    Ok(None) => {}
                                                    Err(_) => direct = None,
                                                }
                                            }
                                            let group_alive = unsafe { libc::kill(-pgid, 0) == 0 };
                                            if direct.is_none() && !group_alive {
                                                break;
                                            }
                                            std::thread::sleep(Duration::from_millis(200));
                                        }
                                        let code = status.as_ref().and_then(|s| s.code()).unwrap_or(-1);
                                        let lifetime_ms = spawned_at.elapsed().as_millis() as u64;
                                        info!(
                                            "[lotus-nest] external child pid {} group gone ({:?}) pane='{}' primary={} lifetime_ms={}",
                                            pid,
                                            status,
                                            exit_pane_id,
                                            close_on_exit,
                                            lifetime_ms
                                        );
                                        if close_on_exit {
                                            exit_tracker.set_primary_group_alive(false);
                                            let ever_presented = exit_tracker.primary_ever_presented();
                                            let remaining = exit_tracker.count_managed_primary_surfaces();
                                            if lifetime_ms < 3000 && !ever_presented && remaining == 0 {
                                                info!(
                                                    "[lotus-nest] primary child exited after {}ms before base surface — leaving host up for detached handoff",
                                                    lifetime_ms
                                                );
                                                return;
                                            }
                                            let mut empty_since: Option<Instant> = None;
                                            let grace = Duration::from_millis(crate::wayland::PRIMARY_EXIT_GRACE_MS);
                                            loop {
                                                if exit_tracker.is_primary_group_alive() {
                                                    return;
                                                }
                                                if exit_tracker.count_managed_primary_surfaces() == 0 {
                                                    let start = *empty_since.get_or_insert_with(Instant::now);
                                                    if start.elapsed() >= grace {
                                                        exit_tracker.request_exit();
                                                        return;
                                                    }
                                                } else {
                                                    empty_since = None;
                                                }
                                                std::thread::sleep(Duration::from_millis(100));
                                            }
                                        } else {
                                            push_renderer_ipc(
                                                &exit_window_id,
                                                "nest:external-exit",
                                                serde_json::json!({
                                                    "pane_id": exit_pane_id,
                                                    "pid": pid,
                                                    "code": code,
                                                    "lifetime_ms": lifetime_ms,
                                                }),
                                            );
                                        }
                                    });
                            }
                            Err(e) => {
                                error!("[lotus-nest] failed to spawn '{}': {}", command, e);
                            }
                        }
                    }

                    let pane = PaneInstance {
                        id: pane_id.clone(),
                        webview: dummy_webview,
                        rect,
                        last_notified_rect: None,
                        last_physical_rect: euclid::default::Rect::new(
                            euclid::default::Point2D::new((rect.origin.x * hidpi_scale_factor_val).round() as i32, (rect.origin.y * hidpi_scale_factor_val).round() as i32),
                            euclid::default::Size2D::new(servo_size.width as i32, servo_size.height as i32),
                        ),
                        z_index,
                        anchor,
                        dock_order,
                        animating: false,
                        is_dirty: true,
                        needs_repaint: false,
                        needs_repaint_since: None,
                        is_visible: visible,
                        pointer_passthrough: false,
                        backdrop_blur: None,
                        drag_regions: Vec::new(),
                        no_drag_regions: Vec::new(),
                        offscreen_ctx,
                        servo_busy: false,
                        pending_servo_size: None,
                        requested_servo_size: servo_size,
                        current_servo_size: servo_size,
                        ready_to_repaint: Arc::new(AtomicBool::new(true)),
                        ready_frame_size: None,
                        first_frame_painted: true,
                        first_frame_painted_time: None,
                        pending_physical_rect: None,
                        is_resizing: false,
                        pending_visible: visible,
                        ghost_tex: None,
                        ghost_tex_size: None,
                        ghost_valid: false,
                        frame_seq: 0,
                        last_presented_seq: 0,
                        is_remote: false,
                        remote_input_fd: None,
                        resize_generation: 0,
                        under_crash_cover: false,
                        await_host_composited_frame: false,
                        external_surface_slot: Some(surface_slot),
                        external_wayland_server: Some(wayland_server),
                        external_wayland_input: Some(wayland_input_handle),
                        external_child_pid: child_pid,
                        external_session_tag: if command.trim().is_empty() { None } else { Some(session_tag) },
                        external_follow_dock: overlay_follow,
                        external_client_upscale_sgsr: client_upscale_sgsr,
                        overlay_resize: overlay_resize.clone(),
                        keep_alive_when_hidden,
                        game_mode_touch,
                    };

                    let fixed = match anchor {
                        PaneAnchor::Left | PaneAnchor::Right => rect.size.width,
                        PaneAnchor::Top | PaneAnchor::Bottom => rect.size.height,
                        _ => 0.0,
                    };
                    crate::layout::ensure_dock_leaf(
                        &mut instance.layout_root,
                        &pane_id,
                        anchor,
                        fixed,
                        dock_order as usize,
                    );
                    instance.panes.insert(pane_id, pane);
                    nest_sync_evdev_touch_capture(instance);
                    let physical_size = instance.window.inner_size();
                    let scale_factor = instance.window.scale_factor() as f32;
                    instance.recalculate_layout(physical_size, scale_factor);
                    // Do not grab here — wait for the game's cursor/lock requests.
                    instance.window.request_redraw();
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::SetGameMode(window_id, mode) => {
                // Nest-ready guard lives here (winit loop), not on the N-API thread,
                // so FIFO CreateExternalAppPane → SetGameMode(true) works (EC4).
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if mode && instance.nested_compositor.is_none() {
                        warn!(
                            "[lotus-nest] setGameMode(true) ignored: nested compositor not started yet"
                        );
                    } else {
                        nest_apply_game_mode(instance, mode, Some(event_loop));
                        info!("[lotus-nest] game mode set: {}", mode);
                        if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                            crate::evdev_pad::ensure_started(window_id.clone(), proxy.clone());
                            crate::evdev_touch::ensure_started(window_id.clone(), proxy.clone());
                        }
                        // overlay = !game_mode — always re-assert so a JS mode
                        // desync cannot leave EVIOCGRAB stuck after "return to game".
                        crate::evdev_pad::set_overlay_mode(!mode);
                        nest_sync_evdev_touch_capture(instance);
                        if !mode {
                            // Overlay: retry EVIOCGRAB so Proton/SDL cannot keep
                            // reading pads if the first grab raced Steam Input.
                            crate::evdev_pad::retry_overlay_grabs();
                        }
                        if mode {
                            crate::evdev_pad::set_key_forward_pane(None);
                        }
                        push_renderer_ipc(
                            &window_id,
                            "nest:game-mode",
                            serde_json::json!({ "game_mode": mode }),
                        );
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::ControllerPadAction {
                window_id,
                action,
                dir,
            } => {
                // Legacy FIFO path — live pad traffic uses drain_pending_pad().
                let injected = self.apply_controller_pad_action(
                    &window_id,
                    &action,
                    dir,
                    Some(event_loop),
                );
                if injected {
                    if let Some(servo) = &self.servo {
                        servo.spin_event_loop();
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::ControllerPadKey {
                window_id,
                pane_id,
                keycode,
                pressed,
            } => {
                self.apply_controller_pad_key(&window_id, &pane_id, keycode, pressed);
            },
            #[cfg(target_os = "linux")]
            EngineCommand::SetOskActive(window_id, active) => {
                crate::evdev_pad::set_osk_active(active);
                crate::evdev_touch::set_osk_active(active);
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if active {
                        if nest_in_overlay_input_mode(instance) {
                            if instance.active_pane_id.is_empty()
                                || nest_is_primary_game(instance, &instance.active_pane_id)
                            {
                                nest_seat_overlay_keyboard_target(instance);
                            } else {
                                let pane_id = instance.active_pane_id.clone();
                                if let Some(pane) = instance.panes.get(&pane_id) {
                                    if let Some(ref ws) = pane.external_wayland_server {
                                        ws.lock().focus_pane(&pane_id);
                                    }
                                }
                            }
                        }
                    } else {
                        if is_gamescope_session() {
                            instance.os_focused = true;
                        }
                        nest_sync_evdev_touch_capture(instance);
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::EvdevTouchFrame {
                window_id,
                events,
                time_ms,
            } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    let has_visible_game_touch = instance.game_mode
                        && instance
                            .panes
                            .values()
                            .any(|p| p.is_visible && p.game_mode_touch);
                    if !nest_in_overlay_input_mode(instance) && !has_visible_game_touch {
                        return;
                    }
                    if !instance.os_focused && is_gamescope_session() {
                        instance.os_focused = true;
                        nest_sync_evdev_touch_capture(instance);
                    }
                    let inner_size = instance.window.inner_size();
                    let scale_factor = instance.window.scale_factor() as f32;
                    let mut needs_wl_frame = false;
                    for pt in events {
                        let phase = match pt.phase {
                            crate::evdev_touch::EvdevTouchPhase::Down => {
                                winit::event::TouchPhase::Started
                            }
                            crate::evdev_touch::EvdevTouchPhase::Move => {
                                winit::event::TouchPhase::Moved
                            }
                            crate::evdev_touch::EvdevTouchPhase::Up => {
                                winit::event::TouchPhase::Ended
                            }
                        };
                        let point =
                            evdev_norm_to_window_physical(pt.norm_x, pt.norm_y, inner_size);
                        if dispatch_touch_point(
                            instance,
                            &self.callback,
                            &window_id,
                            pt.id,
                            phase,
                            point,
                            time_ms,
                            scale_factor,
                            false,
                        ) {
                            needs_wl_frame = true;
                        }
                    }
                    if needs_wl_frame {
                        nest_flush_touch_frame(instance);
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::EvdevTouchCancel { window_id } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    nest_cancel_active_touches(instance, &window_id);
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::SetNestInputConfig {
                window_id,
                config_json,
            } => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&config_json) {
                    if let Some(on) = v.get("touchNative").and_then(|x| x.as_bool()) {
                        crate::evdev_touch::set_user_enabled(on);
                        if on {
                            if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                                crate::evdev_touch::ensure_started(window_id.clone(), proxy.clone());
                            }
                        }
                        if let Some(instance) = self.windows.get(&window_id) {
                            nest_sync_evdev_touch_capture(instance);
                        }
                    }
                    if let Some(ms) = v.get("touchDebounceMs").and_then(|x| x.as_u64()) {
                        crate::evdev_touch::set_debounce_ms(ms);
                    }
                    if let Some(rot_val) = v.get("touchRotation") {
                        let rot = match rot_val.as_str() {
                            Some("auto") | None => rot_val.as_u64().map(|n| n as u32),
                            Some(s) => s.trim().parse::<u32>().ok(),
                        };
                        crate::evdev_touch::set_rotation_override(rot);
                    }
                    if let Some(on) = v.get("evdevMouse").and_then(|x| x.as_bool()) {
                        crate::evdev_mouse::set_user_enabled(on);
                    }
                    if let Some(sens) = v.get("mouseSensitivity").and_then(|x| x.as_f64()) {
                        crate::wayland::input_pipe::set_mouse_sensitivity(sens);
                    }
                } else {
                    warn!("[lotus-nest] SetAtriumInputConfig invalid JSON");
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::SetPacingPolicy { window_id, policy } => {
                crate::pacing::set_runtime_pacing_override(&policy);
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    apply_pacing_policy(instance);
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::SetPadKeyForwardPane(_window_id, pane_id) => {
                crate::evdev_pad::set_key_forward_pane(pane_id);
            },
            #[cfg(target_os = "linux")]
            EngineCommand::SetPadSpatialFocusPane(_window_id, pane_id) => {
                crate::evdev_pad::set_spatial_focus_pane(pane_id);
            },
            #[cfg(target_os = "linux")]
            EngineCommand::ApplyHostUpscale {
                window_id,
                config_json,
            } => {
                match serde_json::from_str::<crate::host_upscale::HostUpscaleConfig>(&config_json) {
                    Ok(cfg) => {
                        let applied = crate::window::set_host_upscale_config(cfg);
                        info!(
                            "[lotus-upscale] apply mode={} rcas={} sgsr_thr={:.5} sgsr_sharp={:.3} edge_dir={} asgsr_floor={:.4} asgsr_ceil={:.4} asgsr_diag={:.3} asgsr_dither={:.3} asgsr_tangent={:.3} asgsr_bite={:.3} rcas_stops={:.3} a4k_mode={} a4k_tier={} a4k_plus_a={}",
                            applied.mode.as_str(),
                            applied.sharpen_rcas,
                            applied.sgsr_edge_threshold,
                            applied.sgsr_edge_sharpness,
                            applied.sgsr_use_edge_direction,
                            applied.asgsr_variance_floor,
                            applied.asgsr_variance_ceil,
                            applied.asgsr_diag_weight,
                            applied.asgsr_dither_amp,
                            applied.asgsr_tangent_shift,
                            applied.asgsr_edge_sharpness,
                            applied.rcas_sharpness_stops,
                            applied.anime4k_mode,
                            applied.anime4k_tier,
                            applied.anime4k_plus_a
                        );
                        if let Some(instance) = self.windows.get_mut(&window_id) {
                            // GL must be current to link FSR/SGSR/RCAS; SoftFifo
                            // early-return must not drop this mode change.
                            let _ = instance.rendering_context.make_current();
                            instance.ensure_host_upscale_shaders();
                            instance.force_scene_repaint = true;
                            #[cfg(target_os = "linux")]
                            {
                                instance.overlay_dirty = true;
                            }
                            // Bump primary seq so scene_needs_present cannot idle-park
                            // on the previous upscale path.
                            if let Some(pid) = instance.primary_game_pane.clone() {
                                if let Some(pane) = instance.panes.get_mut(&pid) {
                                    pane.frame_seq = pane.frame_seq.wrapping_add(1);
                                }
                            }
                            if window_is_viewable(instance) {
                                instance.window.request_redraw();
                            }
                        }
                        push_renderer_ipc(
                            &window_id,
                            "nest:host-upscale",
                            serde_json::json!({
                                "mode": applied.mode.as_str(),
                                "sharpenRcas": applied.sharpen_rcas,
                                "sgsrEdgeThreshold": applied.sgsr_edge_threshold,
                                "sgsrEdgeSharpness": applied.sgsr_edge_sharpness,
                                "sgsrUseEdgeDirection": applied.sgsr_use_edge_direction,
                                "asgsrVarianceFloor": applied.asgsr_variance_floor,
                                "asgsrVarianceCeil": applied.asgsr_variance_ceil,
                                "asgsrDiagWeight": applied.asgsr_diag_weight,
                                "asgsrDitherAmp": applied.asgsr_dither_amp,
                                "asgsrTangentShift": applied.asgsr_tangent_shift,
                                "asgsrEdgeSharpness": applied.asgsr_edge_sharpness,
                                "asgsrPerceptualNoise": applied.asgsr_perceptual_noise,
                                "asgsrPerceptualNoiseAmp": applied.asgsr_perceptual_noise_amp,
                                "rcasSharpnessStops": applied.rcas_sharpness_stops,
                            }),
                        );
                    }
                    Err(e) => {
                        warn!("[lotus-upscale] ApplyHostUpscale bad json: {}", e);
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::SetGameActivityProbe {
                window_id,
                enabled,
                interval_ms,
            } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if enabled {
                        instance.game_activity_probe.enable(interval_ms);
                        instance.force_scene_repaint = true;
                        if window_is_viewable(instance) {
                            instance.window.request_redraw();
                        }
                    } else {
                        let _ = instance.rendering_context.make_current();
                        instance.game_activity_probe.disable(&instance.gl);
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::RegisterHostHotkey {
                window_id,
                id,
                key,
                modifiers,
            } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    match crate::window::parse_keyboard_event_code(&key) {
                        Some(keycode) => {
                            instance.host_hotkeys.insert(
                                id.clone(),
                                crate::window::HostHotkeyBinding {
                                    id: id.clone(),
                                    key: keycode,
                                    modifiers,
                                },
                            );
                            info!(
                                "[lotus-nest] host hotkey registered id={} key={} mods={:#x}",
                                id, key, modifiers
                            );
                        }
                        None => {
                            warn!(
                                "[lotus-nest] registerHostHotkey: unknown KeyboardEvent.code '{}'",
                                key
                            );
                        }
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::UnregisterHostHotkey { window_id, id } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    instance.host_hotkeys.remove(&id);
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::ClearHostHotkeys(window_id) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    instance.host_hotkeys.clear();
                    instance.host_hotkey_pressed.clear();
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::SetNestClipboardImage {
                window_id,
                png_bytes,
            } => {
                if let Some(instance) = self.windows.get(&window_id) {
                    if let Some(ref server) = instance.nested_compositor {
                        server.lock().set_clipboard_image(png_bytes);
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::CaptureNestFrame {
                window_id,
                want_game,
                want_game_hud,
                want_full,
                tx,
            } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    instance.nest_capture_queue.enqueue(
                        crate::gl::nest_capture::PendingCaptureRequest {
                            want_game,
                            want_game_hud,
                            want_full,
                            tx,
                        },
                    );
                    instance.window.request_redraw();
                } else {
                    let _ = tx.send(Err("captureNestFrame: window not found".into()));
                }
            },
            EngineCommand::SetFullscreen(window_id, enabled) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if enabled {
                        instance.window.set_fullscreen(Some(
                            winit::window::Fullscreen::Borderless(None),
                        ));
                    } else {
                        instance.window.set_fullscreen(None);
                    }
                    info!("[lotus-nest] lotus window fullscreen={}", enabled);
                    #[cfg(target_os = "linux")]
                    tag_window_for_gamescope(&instance.window);
                    push_renderer_ipc(
                        &window_id,
                        "nest:fullscreen",
                        serde_json::json!({ "fullscreen": enabled }),
                    );
                    apply_refresh_policy(instance);
                    #[cfg(target_os = "linux")]
                    if let Some(ref ws) = instance.nested_compositor {
                        ws.lock().set_output_refresh(instance.refresh_rate_millihertz);
                    }
                }
            },
            EngineCommand::SetPaneZIndex(window_id, pane_id, z_index) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        pane.z_index = z_index;
                        instance.window.request_redraw();
                    }
                }
            },
            EngineCommand::RemovePane(window_id, pane_id) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    let _ = instance.rendering_context.make_current();
                    crate::gl::compositor::destroy_local_ghost(instance, &pane_id);
                    if let Some(pending) = crate::server::WS_PENDING.get() {
                        pending.remove(&format!("{}:{}", window_id, pane_id));
                    }
                    let _ = instance.panes.remove(&pane_id);
                    #[cfg(target_os = "linux")]
                    {
                        if let Some(ref ws) = instance.nested_compositor {
                            let ws_guard = ws.lock();
                            ws_guard.unregister_pane(&pane_id);
                            ws_guard.drain_pending_gl_cleanup(&instance.gl);
                        }
                        nest_sync_evdev_touch_capture(instance);
                    }
                    // Focus fallback: If the removed pane was active, move focus to primary.
                    if instance.active_pane_id == pane_id {
                        instance.active_pane_id = instance.primary_pane_id.clone();
                    }
                    instance.window.request_redraw();
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::SetExternalClientSize {
                window_id,
                pane_id,
                width,
                height,
            } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(ref ws) = instance.nested_compositor {
                        ws.lock()
                            .set_external_client_size(&pane_id, width, height);
                    }
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        pane.is_dirty = true;
                    }
                    instance.window.request_redraw();
                }
            }
            EngineCommand::SetPaneRectVisual(window_id, pane_id, rect) => {
                // Dock-only move: scale existing buffer into the new quad. No Servo
                // resize and no nested xdg configure until a later SetPaneRect.
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if pane_id == "main" {
                        instance.auto_resize_main = false;
                    }
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        if !pane.is_dirty && pane.last_notified_rect == Some(rect) {
                            return;
                        }
                        let scale_factor = instance.window.scale_factor() as f32;
                        pane.rect = rect;
                        pane.last_notified_rect = Some(rect);
                        let pane_phys = euclid::default::Rect::new(
                            euclid::default::Point2D::new(
                                (rect.origin.x * scale_factor).round() as i32,
                                (rect.origin.y * scale_factor).round() as i32,
                            ),
                            euclid::default::Size2D::new(
                                (rect.size.width * scale_factor).round() as i32,
                                (rect.size.height * scale_factor).round() as i32,
                            ),
                        );
                        // Keep the previous buffer; compositor scales into last_physical_rect.
                        pane.last_physical_rect = pane_phys;
                        pane.pending_physical_rect = None;
                        pane.pending_servo_size = None;
                        pane.is_resizing = false;
                        pane.anchor = PaneAnchor::None;
                        pane.is_dirty = true;
                    }
                    instance.layout_root.set_leaf_detached(&pane_id, true);
                    let physical_size = instance.window.inner_size();
                    let scale_factor = instance.window.scale_factor() as f32;
                    instance.recalculate_layout(physical_size, scale_factor);
                    instance.window.request_redraw();
                }
            }
            EngineCommand::SetPaneRect(window_id, pane_id, rect) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if pane_id == "main" {
                        instance.auto_resize_main = false;
                    }
                    let mut external_resize: Option<(u32, u32)> = None;
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        let scale_factor = instance.window.scale_factor() as f32;
                        let size_changed = pane.last_notified_rect.map(|r| r.size != rect.size).unwrap_or(true);
                        
                        if !size_changed && !pane.is_dirty && pane.last_notified_rect == Some(rect) {
                            return;
                        }
                        
                        pane.rect = rect;
                        pane.last_notified_rect = Some(rect);
                        
                        let pane_phys = euclid::default::Rect::new(
                            euclid::default::Point2D::new((rect.origin.x * scale_factor).round() as i32, (rect.origin.y * scale_factor).round() as i32),
                            euclid::default::Size2D::new((rect.size.width * scale_factor).round() as i32, (rect.size.height * scale_factor).round() as i32)
                        );
                        pane.pending_physical_rect = Some(pane_phys);
                        pane.last_physical_rect = pane_phys;
                        pane.anchor = PaneAnchor::None;

                        let servo_size = ServoPhysicalSize::new(
                            ((rect.size.width * scale_factor).round() as u32).max(1),
                            ((rect.size.height * scale_factor).round() as u32).max(1)
                        );

                        #[cfg(target_os = "linux")]
                        if pane.external_wayland_server.is_some() {
                            external_resize = Some((servo_size.width, servo_size.height));
                        }
                        
                        debug!("Rust: SetPaneRect for '{}' -> {:?} (Physical: {}x{})", pane_id, rect, servo_size.width, servo_size.height);
                        
                        if size_changed || pane.is_dirty {
                            pane.is_resizing = true;
                            if size_changed {
                                // Physical resize: Hold the Nuclear Flip until Servo responds
                                pane.pending_servo_size = Some(servo_size);
                            }
                        } else {
                            // No change needed, but ensure we don't leave it in resizing state
                            pane.is_resizing = false;
                            pane.ghost_valid = false;
                            pane.pending_physical_rect = None;
                        }
                    }
                    #[cfg(target_os = "linux")]
                    if let Some((w, h)) = external_resize {
                        if let Some(ref ws) = instance.nested_compositor {
                            ws.lock().send_resize_pane(&pane_id, w, h);
                        }
                    }
                    instance.layout_root.set_leaf_detached(&pane_id, true);
                    let physical_size = instance.window.inner_size();
                    let scale_factor = instance.window.scale_factor() as f32;
                    instance.recalculate_layout(physical_size, scale_factor);
                    instance.window.request_redraw();
                }
            },
            EngineCommand::SetPaneSize(window_id, pane_id, width, height) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    let size = if width.is_finite() && width > 0.0 {
                        width
                    } else if height.is_finite() && height > 0.0 {
                        height
                    } else {
                        1.0
                    };
                    let tree_changed = instance.layout_root.set_leaf_fixed_size(&pane_id, size);
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        match pane.anchor {
                            PaneAnchor::Left | PaneAnchor::Right => {
                                if width.is_finite() {
                                    pane.rect.size.width = width.max(1.0);
                                }
                            }
                            PaneAnchor::Top | PaneAnchor::Bottom => {
                                if height.is_finite() {
                                    pane.rect.size.height = height.max(1.0);
                                }
                            }
                            PaneAnchor::Fill | PaneAnchor::None => {}
                        }
                        if tree_changed {
                            pane.is_dirty = true;
                        }
                    }
                    if tree_changed && instance.layout_batch_depth == 0 {
                        let physical_size = instance.window.inner_size();
                        let scale_factor = instance.window.scale_factor() as f32;
                        debug!("Rust: SetPaneSize for '{}' -> tree Fixed({})", pane_id, size);
                        instance.recalculate_layout(physical_size, scale_factor);
                        instance.window.request_redraw();
                    }
                }
            },
            EngineCommand::SetPaneWeight(window_id, pane_id, weight) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if instance.layout_root.set_leaf_weight(&pane_id, weight) {
                        if let Some(pane) = instance.panes.get_mut(&pane_id) {
                            pane.is_dirty = true;
                        }
                        if instance.layout_batch_depth == 0 {
                            let physical_size = instance.window.inner_size();
                            let scale_factor = instance.window.scale_factor() as f32;
                            instance.recalculate_layout(physical_size, scale_factor);
                            instance.window.request_redraw();
                        }
                    }
                }
            },
            EngineCommand::SetSplitWeights(window_id, split_id, payload_json) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    let ok = match serde_json::from_str::<serde_json::Value>(&payload_json) {
                        Ok(payload) => {
                            if let Some(arr) = payload.as_array() {
                                let vals: Vec<f32> = arr.iter().filter_map(|v| v.as_f64().map(|x| x as f32)).collect();
                                instance.layout_root.set_split_weights_list(&split_id, &vals)
                            } else if let Some(obj) = payload.as_object() {
                                let mut map = std::collections::HashMap::new();
                                for (k, v) in obj {
                                    if let Some(n) = v.as_f64() {
                                        map.insert(k.clone(), n as f32);
                                    }
                                }
                                instance.layout_root.set_split_weights_map(&split_id, &map)
                            } else {
                                false
                            }
                        }
                        Err(_) => false,
                    };
                    if ok && instance.layout_batch_depth == 0 {
                        let physical_size = instance.window.inner_size();
                        let scale_factor = instance.window.scale_factor() as f32;
                        instance.recalculate_layout(physical_size, scale_factor);
                        instance.window.request_redraw();
                    }
                }
            },
            EngineCommand::SetSplitSizes(window_id, split_id, payload_json) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    let ok = match serde_json::from_str::<serde_json::Value>(&payload_json) {
                        Ok(payload) => {
                            if let Some(arr) = payload.as_array() {
                                let vals: Vec<f32> = arr.iter().filter_map(|v| v.as_f64().map(|x| x as f32)).collect();
                                instance.layout_root.set_split_sizes_list(&split_id, &vals)
                            } else if let Some(obj) = payload.as_object() {
                                let mut map = std::collections::HashMap::new();
                                for (k, v) in obj {
                                    if let Some(n) = v.as_f64() {
                                        map.insert(k.clone(), n as f32);
                                    }
                                }
                                instance.layout_root.set_split_sizes_map(&split_id, &map)
                            } else {
                                false
                            }
                        }
                        Err(_) => false,
                    };
                    if ok && instance.layout_batch_depth == 0 {
                        let physical_size = instance.window.inner_size();
                        let scale_factor = instance.window.scale_factor() as f32;
                        instance.recalculate_layout(physical_size, scale_factor);
                        instance.window.request_redraw();
                    }
                }
            },
            EngineCommand::BeginLayoutBatch(window_id) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    instance.layout_batch_depth = instance.layout_batch_depth.saturating_add(1);
                }
            },
            EngineCommand::EndLayoutBatch(window_id) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    instance.layout_batch_depth = instance.layout_batch_depth.saturating_sub(1);
                    if instance.layout_batch_depth == 0 {
                        let physical_size = instance.window.inner_size();
                        let scale_factor = instance.window.scale_factor() as f32;
                        instance.recalculate_layout(physical_size, scale_factor);
                        instance.window.request_redraw();
                    }
                }
            },
            EngineCommand::SetPaneVisible(window_id, pane_id, visible) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    nest_set_pane_visible(instance, &pane_id, visible);
                    let physical_size = instance.window.inner_size();
                    let scale_factor = instance.window.scale_factor() as f32;
                    instance.recalculate_layout(physical_size, scale_factor);
                    instance.window.request_redraw();
                }
            },
            EngineCommand::SetPaneKeepAliveWhenHidden(window_id, pane_id, keep_alive) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        pane.keep_alive_when_hidden = keep_alive;
                    }
                    #[cfg(target_os = "linux")]
                    if let Some(ref ws) = instance.nested_compositor {
                        ws.lock().send_pane_keep_alive(&pane_id, keep_alive);
                    }
                }
            },
            EngineCommand::SetPaneGameModeTouch(window_id, pane_id, enabled) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        pane.game_mode_touch = enabled;
                    }
                    #[cfg(target_os = "linux")]
                    nest_sync_evdev_touch_capture(instance);
                }
            },
            EngineCommand::SendPaneActivityHeartbeat(window_id, pane_id, x, y) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        let handled_external = {
                            #[cfg(target_os = "linux")]
                            {
                                if let Some(ref ws) = pane.external_wayland_server {
                                    ws.lock().send_pane_activity_heartbeat(&pane_id, x, y);
                                    true
                                } else {
                                    false
                                }
                            }
                            #[cfg(not(target_os = "linux"))]
                            {
                                false
                            }
                        };
                        if !handled_external && !pane.is_remote {
                            let pt1 = servo::WebViewPoint::Device(Point2D::new(x as f32, y as f32));
                            let pt2 = servo::WebViewPoint::Device(Point2D::new((x + 1.0) as f32, y as f32));
                            pane.webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(pt1)));
                            pane.webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(pt2)));
                            pane.webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(pt1)));
                        }
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::GetNestedWaylandInfo { window_id, reply } => {
                let info = self.windows.get(&window_id).and_then(|instance| {
                    instance.nested_compositor.as_ref().map(|ws| {
                        let srv = ws.lock();
                        (
                            srv.socket_name.clone(),
                            srv.runtime_dir.to_string_lossy().into_owned(),
                        )
                    })
                });
                let _ = reply.send(info);
            },
            EngineCommand::HasCookies { url, names, reply } => {
                let res = match url::Url::parse(&url) {
                    Ok(parsed) => {
                        let servo = self.ensure_servo();
                        let cookies = servo
                            .site_data_manager()
                            .cookies_for_url(parsed, servo::CookieSource::HTTP);
                        let mut out = HashMap::with_capacity(names.len());
                        for name in names {
                            let present = cookies.iter().any(|c| c.name() == name);
                            out.insert(name, present);
                        }
                        Ok(out)
                    }
                    Err(e) => Err(format!("invalid url: {}", e)),
                };
                let _ = reply.send(res);
            },
            EngineCommand::SetPanePassthrough(window_id, pane_id, passthrough) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        pane.pointer_passthrough = passthrough;
                    }
                }
            },
            EngineCommand::SetPaneBackdropBlur(window_id, pane_id, blur_cfg) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        pane.backdrop_blur = blur_cfg;
                        instance.window.request_redraw();
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::CoverRemoteWithCrashChrome {
                window_id,
                remote_pane_id,
                crash_pane_id,
            } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    let scale_factor = instance.window.scale_factor() as f32;
                    // Prefer the remote's laid-out slot; if it was hidden/zero, fall back to
                    // the crash pane's current rect (it may already be holding the dock slot).
                    let cover_phys = {
                        let remote_phys = instance
                            .panes
                            .get(&remote_pane_id)
                            .map(|p| p.last_physical_rect)
                            .filter(|r| r.size.width > 0 && r.size.height > 0);
                        let crash_phys = instance
                            .panes
                            .get(&crash_pane_id)
                            .map(|p| p.last_physical_rect)
                            .filter(|r| r.size.width > 0 && r.size.height > 0);
                        remote_phys.or(crash_phys)
                    };

                    if let Some(phys) = cover_phys {
                        let logical = euclid::Rect::new(
                            euclid::Point2D::new(
                                phys.origin.x as f32 / scale_factor,
                                phys.origin.y as f32 / scale_factor,
                            ),
                            euclid::Size2D::new(
                                phys.size.width as f32 / scale_factor,
                                phys.size.height as f32 / scale_factor,
                            ),
                        );
                        if let Some(crash) = instance.panes.get_mut(&crash_pane_id) {
                            crash.rect = logical;
                            crash.last_notified_rect = Some(logical);
                            crash.last_physical_rect = phys;
                            crash.anchor = PaneAnchor::None;
                            // Below select overlay (i32::MAX) but above normal content.
                            crash.z_index = 2_000_000;
                            // Eager visibility: hit-testing uses is_visible; waiting for a
                            // layout flip left crash chrome painted (staged) but unclickable.
                            crash.pending_visible = true;
                            crash.is_visible = true;
                            crash.is_dirty = true;
                            crash.pending_physical_rect = Some(phys);
                        }
                    } else if let Some(crash) = instance.panes.get_mut(&crash_pane_id) {
                        crash.anchor = PaneAnchor::None;
                        crash.z_index = 2_000_000;
                        crash.pending_visible = true;
                        crash.is_visible = true;
                        crash.is_dirty = true;
                    }

                    let _ = instance.rendering_context.make_current();
                    if let Some(remote) = instance.panes.get_mut(&remote_pane_id) {
                        // Stay in the dock / compositor so the successor engine gets vsync.
                        remote.pending_visible = true;
                        remote.is_dirty = true;
                        remote.under_crash_cover = true;
                    }

                    let physical_size = instance.window.inner_size();
                    instance.recalculate_layout(physical_size, scale_factor);
                    instance.window.request_redraw();
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::ArmCrashCoverFreshFrame {
                window_id,
                remote_pane_id,
            } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    let _ = instance.rendering_context.make_current();
                    if let Some(remote) = instance.panes.get_mut(&remote_pane_id) {
                        if let Some(old_fd) = remote.remote_input_fd.take() {
                            if old_fd >= 0 {
                                unsafe { libc::close(old_fd) };
                            }
                        }
                        // Do not force under_crash_cover here — silent autoRespawn has no
                        // chrome and must keep drawing; cover mode already set the flag.
                        remote.await_host_composited_frame = true;
                        remote.current_servo_size = ServoPhysicalSize::new(0, 0);
                        remote.resize_generation = 1;
                        remote.servo_busy = false;
                        remote.ready_frame_size = None;
                        remote.first_frame_painted = false;
                        let target_w = remote.last_physical_rect.size.width.max(1) as u32;
                        let target_h = remote.last_physical_rect.size.height.max(1) as u32;
                        remote.requested_servo_size = ServoPhysicalSize::new(target_w, target_h);
                    }
                    instance.window.request_redraw();
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::ClearRemoteCrashCover {
                window_id,
                remote_pane_id,
            } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(remote) = instance.panes.get_mut(&remote_pane_id) {
                        remote.under_crash_cover = false;
                        remote.await_host_composited_frame = false;
                    }
                    instance.window.request_redraw();
                }
            },
            EngineCommand::FocusPane(window_id, pane_id) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    // External nest panes (Ghostty/Discordo) need WL keyboard seat
                    // focus, not just sticky active_pane_id — otherwise clicks work
                    // but keystrokes never reach the client after dock F9 / focus().
                    #[cfg(target_os = "linux")]
                    nest_set_keyboard_focus(instance, &pane_id);
                    #[cfg(not(target_os = "linux"))]
                    {
                        instance.active_pane_id = pane_id;
                    }
                }
            },
            #[cfg(target_os = "linux")]
            EngineCommand::AttachRemotePaneInput(window_id, pane_id, fd) => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    let mut attached_fd: Option<std::os::unix::io::RawFd> = None;
                    if let Some(pane) = instance.panes.get_mut(&pane_id) {
                        if let Some(old_fd) = pane.remote_input_fd.replace(fd) {
                            if old_fd >= 0 {
                                unsafe { libc::close(old_fd) };
                            }
                        }
                        pane.resize_generation = 1;
                        pane.servo_busy = false;
                        let target_w = pane.last_physical_rect.size.width.max(1) as u32;
                        let target_h = pane.last_physical_rect.size.height.max(1) as u32;
                        pane.requested_servo_size = ServoPhysicalSize::new(target_w, target_h);
                        if !pane.first_frame_painted {
                            pane.current_servo_size = ServoPhysicalSize::new(0, 0);
                            pane.ready_frame_size = None;
                        }
                        attached_fd = Some(fd);
                    } else {
                        unsafe { libc::close(fd); }
                    }
                    if let Some(ctrl_fd) = attached_fd {
                        sync_minimized_from_os(instance);
                        apply_refresh_policy(instance);
                        send_remote_display_timing(ctrl_fd, instance.refresh_rate_millihertz);
                        let presentation_time_ns = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos() as u64)
                            .unwrap_or(0);
                        let surface_id = format!("{}:{}", window_id, pane_id);
                        send_remote_vsync(ctrl_fd, &surface_id, presentation_time_ns);
                        let physical_size = instance.window.inner_size();
                        let scale_factor = instance.window.scale_factor() as f32;
                        instance.recalculate_layout(physical_size, scale_factor);
                        instance.window.request_redraw();
                    }
                } else {
                    unsafe { libc::close(fd); }
                }
            },
            EngineCommand::ShowSelectControl { window_id, pane_id, prompt } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    // If an existing select control was open, submit or dismiss it
                    if let Some(mut prev_active) = instance.active_select.take() {
                        instance.active_pane_id = prev_active.previous_active_pane_id;
                        if prev_active.allow_multiple {
                            prev_active.prompt.submit();
                        } else {
                            prev_active.prompt.select(prev_active.initial_selected_options.clone());
                            prev_active.prompt.submit();
                        }
                    }

                    let scale_factor = instance.window.scale_factor() as f32;
                    let (pane_px, pane_py) = if let Some(pane) = instance.panes.get(&pane_id) {
                        let (x, y, _, _) = pane.input_physical_rect(scale_factor);
                        (x, y)
                    } else {
                        (0.0, 0.0)
                    };

                    let control_id = prompt.0.id();
                    let control_id_str = format!("{:?}", control_id);
                    let pos = prompt.0.position();
                    let window_phys_x = pane_px + pos.min.x as f32;
                    let window_phys_y = pane_py + pos.min.y as f32;
                    let window_phys_w = pos.width() as f32;
                    let window_phys_h = pos.height() as f32;

                    let logical_x = window_phys_x / scale_factor;
                    let logical_y = window_phys_y / scale_factor;
                    let logical_w = window_phys_w / scale_factor;
                    let logical_h = window_phys_h / scale_factor;

                    let formatted_options: Vec<serde_json::Value> = prompt.0.options().iter().map(|item| {
                        match item {
                            servo::SelectElementOptionOrOptgroup::Option(opt) => {
                                serde_json::json!({
                                    "type": "option",
                                    "id": opt.id,
                                    "label": opt.label,
                                    "is_disabled": opt.is_disabled,
                                })
                            },
                            servo::SelectElementOptionOrOptgroup::Optgroup { label, options } => {
                                let opts: Vec<serde_json::Value> = options.iter().map(|opt| {
                                    serde_json::json!({
                                        "id": opt.id,
                                        "label": opt.label,
                                        "is_disabled": opt.is_disabled,
                                    })
                                }).collect();
                                serde_json::json!({
                                    "type": "optgroup",
                                    "label": label,
                                    "options": opts,
                                })
                            }
                        }
                    }).collect();

                    let selected_options = prompt.0.selected_options();
                    let allow_multiple = prompt.0.allow_select_multiple();

                    let previous_active_pane_id = instance.active_pane_id.clone();
                    instance.active_pane_id = "__lotus_select_overlay".to_string();

                    instance.active_select = Some(ActiveSelectPrompt {
                        control_id,
                        control_id_str: control_id_str.clone(),
                        pane_id: pane_id.clone(),
                        previous_active_pane_id,
                        initial_selected_options: selected_options.clone(),
                        prompt: prompt.0,
                        allow_multiple,
                    });

                    let payload = serde_json::json!({
                        "event": "select-element-open",
                        "window_id": window_id,
                        "pane_id": pane_id,
                        "id": control_id_str,
                        "rect": {
                            "x": logical_x,
                            "y": logical_y,
                            "width": logical_w,
                            "height": logical_h
                        },
                        "options": formatted_options,
                        "selectedOptions": selected_options,
                        "allowMultiple": allow_multiple
                    });

                    if let Ok(msg) = rmp_serde::encode::to_vec(&payload) {
                        if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                            let _ = proxy.send_event(EngineCommand::IpcMessage(window_id.clone(), msg));
                        }
                    }
                }
            },
            EngineCommand::HideSelectControl { window_id, control_id } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(active) = &instance.active_select {
                        if active.control_id == control_id {
                            let mut active = instance.active_select.take().unwrap();
                            instance.active_pane_id = active.previous_active_pane_id;
                            if active.allow_multiple {
                                active.prompt.submit();
                            } else {
                                active.prompt.select(active.initial_selected_options.clone());
                                active.prompt.submit();
                            }
                            if let Some(overlay) = instance.panes.get_mut("__lotus_select_overlay") {
                                overlay.pending_visible = false;
                                overlay.is_dirty = true;
                                let physical_size = instance.window.inner_size();
                                let scale_factor = instance.window.scale_factor() as f32;
                                instance.recalculate_layout(physical_size, scale_factor);
                                instance.window.request_redraw();
                            }
                            if let Ok(msg) = rmp_serde::encode::to_vec(&serde_json::json!({
                                "event": "select-element-close",
                                "window_id": window_id,
                            })) {
                                if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                                    let _ = proxy.send_event(EngineCommand::IpcMessage(window_id.clone(), msg));
                                }
                            }
                        }
                    }
                }
            },
            EngineCommand::UpdateSelectControl { window_id, control_id, selected_indices } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(active) = &mut instance.active_select {
                        if active.control_id_str == control_id || control_id.is_empty() {
                            let indices: Vec<usize> = selected_indices.into_iter().map(|i| i as usize).collect();
                            active.prompt.select(indices);
                        }
                    }
                }
            },
            EngineCommand::SubmitSelectControl { window_id, control_id: _, selected_indices } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(mut active) = instance.active_select.take() {
                        instance.active_pane_id = active.previous_active_pane_id;
                        let indices: Vec<usize> = selected_indices.into_iter().map(|i| i as usize).collect();
                        active.prompt.select(indices);
                        active.prompt.submit();
                    }
                    if let Some(overlay) = instance.panes.get_mut("__lotus_select_overlay") {
                        overlay.pending_visible = false;
                        overlay.is_dirty = true;
                        let physical_size = instance.window.inner_size();
                        let scale_factor = instance.window.scale_factor() as f32;
                        instance.recalculate_layout(physical_size, scale_factor);
                        instance.window.request_redraw();
                    }
                    if let Ok(msg) = rmp_serde::encode::to_vec(&serde_json::json!({
                        "event": "select-element-close",
                        "window_id": window_id,
                    })) {
                        if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                            let _ = proxy.send_event(EngineCommand::IpcMessage(window_id.clone(), msg));
                        }
                    }
                }
            },
            EngineCommand::DismissSelectControl { window_id, control_id: _ } => {
                if let Some(instance) = self.windows.get_mut(&window_id) {
                    if let Some(mut active) = instance.active_select.take() {
                        instance.active_pane_id = active.previous_active_pane_id;
                        active.prompt.select(active.initial_selected_options.clone());
                        active.prompt.submit();
                    }
                    if let Some(overlay) = instance.panes.get_mut("__lotus_select_overlay") {
                        overlay.pending_visible = false;
                        overlay.is_dirty = true;
                        let physical_size = instance.window.inner_size();
                        let scale_factor = instance.window.scale_factor() as f32;
                        instance.recalculate_layout(physical_size, scale_factor);
                        instance.window.request_redraw();
                    }
                    if let Ok(msg) = rmp_serde::encode::to_vec(&serde_json::json!({
                        "event": "select-element-close",
                        "window_id": window_id,
                    })) {
                        if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                            let _ = proxy.send_event(EngineCommand::IpcMessage(window_id.clone(), msg));
                        }
                    }
                }
            },
        }
        
        // Mirror leading skip_spin — trailing spin on RedrawWindow/ExecuteScript/pad
        // re-queued NewFrameReady into the same drain and starved paint.
        if !skip_spin {
            if let Some(servo) = &self.servo {
                servo.spin_event_loop();
            }
        }
        // Wait (or WaitUntil from about_to_wait). Poll fought phase-align and bunched frames.
        event_loop.set_control_flow(ControlFlow::Wait);
    }

}
