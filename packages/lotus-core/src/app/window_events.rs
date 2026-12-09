//! Winit WindowEvent handling (redraw, input, resize) for LotusApp.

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
    pub(super) fn handle_window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        // Log every RedrawRequested BEFORE any guard, so we know if winit is dispatching it at all
        if matches!(event, WindowEvent::RedrawRequested) {
            // info!("Rust: [RAW] RedrawRequested fired for winit id {:?}, known windows: {}", 
            //    window_id, self.winit_id_to_uuid.len());
        }

        match event {
            WindowEvent::ThemeChanged(theme) => {
                if let Some(uuid) = self.winit_id_to_uuid.get(&window_id) {
                     let theme_str = match theme {
                        winit::window::Theme::Dark => "dark",
                        winit::window::Theme::Light => "light",
                    };
                    info!("Theme changed to {} for window {}", theme_str, uuid);
                    
                    if let Some(instance) = self.windows.get(uuid) {
                         let script = format!(r#"
                            if (window.lotus) {{
                                window.lotus.theme = '{}';
                                window.lotus.emit('theme-changed', '{}');
                                try {{ document.documentElement.dataset.theme = '{}'; }} catch(e) {{}}
                            }}
                        "#, theme_str, theme_str, theme_str);
                         for pane in instance.panes.values() {
                            pane.webview.evaluate_javascript(&script, |_| {});
                         }
                    }

                    let mut theme_msg = Vec::new();
                    if rmp_serde::encode::write(&mut theme_msg, &serde_json::json!({
                        "event": "theme-changed",
                        "theme": theme_str
                    })).is_ok() {
                        let mut wrapped = Vec::with_capacity(theme_msg.len() + 1);
                        wrapped.push(MSG_TYPE_DATA);
                        wrapped.extend(theme_msg);
                        self.callback.call(("global".to_string(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                    }
                }
            },
            _ => {}
        }

        // Edges only here; focus steps are applied in about_to_wait (one per turn).
        #[cfg(target_os = "linux")]
        self.drain_pad_input(false, Some(event_loop));

        if let Some(servo) = &self.servo {
            servo.spin_event_loop();
        }
        // about_to_wait upgrades to WaitUntil(refresh) under gamescope — keep Wait here.
        event_loop.set_control_flow(ControlFlow::Wait);

        if let Some(uuid) = self.winit_id_to_uuid.get(&window_id).cloned() {
            if let Some(instance) = self.windows.get_mut(&uuid) {
                match event {
                    WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                        info!("Rust: Scale factor changed to {}", scale_factor);
                        let sf = scale_factor as f32;
                        for pane in instance.panes.values_mut() {
                            pane.webview.set_hidpi_scale_factor(euclid::Scale::new(sf));
                        }
                        // Use live inner_size — active_window_size lags until nuclear flip
                        // and would stage layout for the wrong physical size on maximize /
                        // monitor moves that fire ScaleFactorChanged with Resized.
                        let live = instance.window.inner_size();
                        instance.recalculate_layout(live, sf);
                        instance.window.request_redraw();
                    },
                    WindowEvent::CloseRequested => {
                        info!("Rust: Window close requested");
                        
                        // Save window state before closing
                        if let Some(state) = APP_STATE.get() {
                            if let Ok(mut s) = state.lock() {
                                let position = instance.window.outer_position().ok();
                                let size = instance.window.inner_size();
                                let window_state = window_state::WindowState {
                                    x: position.map(|p| p.x).unwrap_or(0),
                                    y: position.map(|p| p.y).unwrap_or(0),
                                    width: size.width,
                                    height: size.height,
                                    maximized: instance.window.is_maximized(),
                                    fullscreen: false, // Default for now
                                };
                                s.window_states.save_window_state(&uuid, window_state);
                            }
                        }
                        if let Some(mut closing) = self.windows.remove(&uuid) {
                            #[cfg(target_os = "linux")]
                            nest_teardown_window(&mut closing);
                        }
                        self.winit_id_to_uuid.remove(&window_id);
                        let mut close_msg = Vec::new();
                        if rmp_serde::encode::write(&mut close_msg, &serde_json::json!({"event": "window-closed", "window_id": uuid})).is_ok() {
                            let mut wrapped = Vec::with_capacity(close_msg.len() + 1);
                            wrapped.push(MSG_TYPE_DATA);
                            wrapped.extend(close_msg);
                            self.callback.call((uuid.clone(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                        }
                        info!("Rust: Window '{}' closed. {} windows remaining", uuid, self.windows.len());

                        // Clean up per-window metadata to avoid unbounded growth
                        // across many open/close cycles.
                        if let Some(state) = APP_STATE.get() {
                            if let Ok(mut s) = state.lock() {
                                s.window_metadata.remove(&uuid);
                                s.window_start_times.remove(&uuid);
                            }
                        }
                        // Drop any buffered outgoing frames for this window.
                        if let Some(p) = WS_PENDING.get() { p.remove(&uuid); }
                        if self.windows.is_empty() {
                            info!("Rust: Last window closed, exiting event loop");
                            std::thread::spawn(|| {
                                std::thread::sleep(std::time::Duration::from_millis(1000));
                                fast_exit(0);
                            });
                            event_loop.exit();
                        }
                    },
                    WindowEvent::RedrawRequested => {
                        #[cfg(target_os = "linux")]
                        let nested_gen_at_start = NESTED_REDRAW_GEN.load(Ordering::SeqCst);
                        #[cfg(target_os = "linux")]
                        {
                            GAMESCOPE_CADENCE_PENDING.store(false, Ordering::SeqCst);
                            // Keep NESTED_REDRAW_PENDING set until after present so commits
                            // mid-frame coalesce instead of queuing a short follow-up present.
                            if is_gamescope_session() {
                                static REDRAW_N: AtomicU64 = AtomicU64::new(0);
                                let n = REDRAW_N.fetch_add(1, Ordering::Relaxed) + 1;
                                if n <= 8 || n % 120 == 0 {
                                    nest_host_diag(&format!(
                                        "RedrawRequested #{n} focused={} occluded={} nested={}",
                                        instance.os_focused,
                                        instance.os_occluded,
                                        instance.nested_compositor.is_some()
                                    ));
                                }
                            }
                        }
                        sync_minimized_from_os(instance);
                        instance.zero_size = {
                            let s = instance.window.inner_size();
                            s.width == 0 || s.height == 0
                        };
                        apply_refresh_policy(instance);

                        // Explicitly hidden (minimize/occlude/0×0): skip paint/composite, but
                        // still present so Wayland frame callbacks are released (otherwise
                        // RedrawRequested busy-loops and pegs the host/Node event loop).
                        if !window_is_viewable(instance) {
                            trace!("Rust: [Lifecycle] RedrawRequested occluded (Guard A — no blocking swap)");
                            #[cfg(target_os = "linux")]
                            let slow_fd = {
                                let due = instance
                                    .last_occluded_frame_done
                                    .map(|t| t.elapsed() >= Duration::from_millis(150))
                                    .unwrap_or(true);
                                if due {
                                    instance.last_occluded_frame_done = Some(Instant::now());
                                    if let Some(ref ws) = instance.nested_compositor {
                                        let now_ms = (std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .unwrap_or_default()
                                            .as_millis()
                                            & 0xFFFFFFFF) as u32;
                                        let server = ws.lock();
                                        server.notify_frame_done(now_ms);
                                        server.release_previous_buffer();
                                    }
                                }
                                due
                            };
                            #[cfg(not(target_os = "linux"))]
                            {
                                instance.window.pre_present_notify();
                                let _ = instance.rendering_context.make_current();
                                let _ = gl::nest_host_present(instance);
                            }
                            #[cfg(target_os = "linux")]
                            {
                                let _ = slow_fd;
                            }
                            #[cfg(target_os = "linux")]
                            nest_finish_nested_redraw(instance, nested_gen_at_start);
                        } else {
                        // SoftFifo not due yet: skip paint/composite/swap entirely.
                        // Leave NESTED_REDRAW_PENDING set so commits coalesce; about_to_wait
                        // WaitUntil requests redraw when the gate is due. force_scene_repaint
                        // / overlay_dirty piggyback on that same gate — bypassing it here
                        // free-ran the mailbox (hitch / one-frame rewind).
                        #[cfg(target_os = "linux")]
                        if crate::pacing::soft_fifo_enforced(instance) {
                            let due = if instance.scene_ready_for_swap {
                                crate::pacing::soft_fifo_gate_due()
                            } else {
                                crate::pacing::soft_fifo_composite_due()
                            };
                            if !due {
                                return;
                            }
                        }

                        let _ = instance.rendering_context.make_current();
                        let window_size = instance.window.inner_size();
                        let scale_factor = instance.window.scale_factor() as f32;
                        #[cfg(target_os = "linux")]
                        let pacing_diag = crate::nest_config::get().pacing_diag;
                        #[cfg(target_os = "linux")]
                        let frame_t0 = pacing_diag.then(std::time::Instant::now);

                        // Coalesce gutter drag to once per frame before paint/layout flush.
                        if instance.flush_pending_gutter_drag(scale_factor) {
                            instance.recalculate_layout(window_size, scale_factor);
                        }

                        #[cfg(target_os = "linux")]
                        let poll_ms = frame_t0
                            .map(|t| t.elapsed().as_secs_f32() * 1000.0)
                            .unwrap_or(0.0);
                        #[cfg(target_os = "linux")]
                        let servo_t0 = pacing_diag.then(std::time::Instant::now);

                        trace!("Rust: [Lifecycle] RedrawRequested (FBO) for window size {}x{}", window_size.width, window_size.height);

                        // SoftFifo GameActive: if the gate budget is thin, skip Servo/HUD
                        // paint and composite last FBOs so overlay work cannot delay the
                        // game pageflip. needs_repaint stays set for a later catch-up.
                        #[cfg(target_os = "linux")]
                        let defer_overlay_servo =
                            crate::pacing::should_defer_overlay_servo_paint(instance);
                        #[cfg(not(target_os = "linux"))]
                        let defer_overlay_servo = false;
                        // In live gameplay (game_mode + GameActive), push visible HUD/Servo paints
                        // post-swap (into the ~12ms idle window after eglSwapBuffers) so a
                        // WebRender context switch/paint never blows the vblank gate.
                        #[cfg(target_os = "linux")]
                        let defer_servo_post_swap = instance.game_mode
                            && instance.nested_compositor.is_some()
                            && crate::pacing::present_activity(instance)
                                == crate::pacing::PresentActivity::GameActive;
                        #[cfg(not(target_os = "linux"))]
                        let defer_servo_post_swap = false;

                        unsafe {
                            // 1. UNIVERSAL PAINT BLOCK
                            // Paint any panes that have new rendered frames ready in Servo
                            let mut overlay_painted = false;
                            for p in instance.panes.values_mut() {
                                if p.is_remote {
                                    continue;
                                }
                                // During live gameplay, never switch GL context to paint hidden Servo panes.
                                if defer_servo_post_swap && !p.is_visible && !p.pending_visible {
                                    continue;
                                }
                                // first_frame_painted && frame_seq>0 ⇒ we already have an FBO to composite.
                                if (defer_overlay_servo || defer_servo_post_swap)
                                    && p.needs_repaint
                                    && p.first_frame_painted
                                    && p.frame_seq > 0
                                {
                                    #[cfg(target_os = "linux")]
                                    if p.is_visible || p.pending_visible {
                                        instance.overlay_dirty = true;
                                    }
                                    continue;
                                }
                                if paint_servo_pane(p, &instance.gl) {
                                    overlay_painted = true;
                                }
                            }

                            // 2. Pull remote SHM before flip integrity — remotes mark
                            // ready_frame_size here so they participate in queue-of-1.
                            let preflight_remote_frames: Vec<String> = Vec::new();
                            let preflight_cover_ready: Vec<(String, u64)> = Vec::new();

                            // AGGREGATION: If any pane completed its initial painted frame,
                            // emit ready-to-show if all visible panes are now painted.
                            if !instance.emitted_ready_to_show {
                                let all_ready = instance.panes.values().all(|p| !p.pending_visible || p.first_frame_painted);
                                if all_ready {
                                    instance.emitted_ready_to_show = true;
                                    if let Ok(msg) = rmp_serde::encode::to_vec(&serde_json::json!({
                                        "event": "ready-to-show",
                                        "window_id": uuid,
                                    })) {
                                        let mut wrapped = Vec::with_capacity(msg.len() + 1);
                                        wrapped.push(MSG_TYPE_DATA);
                                        wrapped.extend(msg);
                                        self.callback.call((uuid.clone(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                                    }
                                }
                            }

                            // Always import nest DMA-BUFs before composite, UNLESS `scene_tex`
                            // already holds an unswapped SoftFifo frame (Deferred or Missed).
                            // Pumping over an unswapped frame would discard it and cause 30fps skips.
                            #[cfg(target_os = "linux")]
                            let hold_unswapped_scene = instance.scene_ready_for_swap
                                && crate::pacing::soft_fifo_enforced(instance);
                            #[cfg(target_os = "linux")]
                            if !hold_unswapped_scene {
                                if let Some(ref ws) = instance.nested_compositor {
                                    let mut server = ws.lock();
                                    let dirty_panes = server.pump_frames(&instance.gl);
                                    for pid in dirty_panes {
                                        if let Some(p) = instance.panes.get_mut(&pid) {
                                            p.is_dirty = true;
                                            // scene_needs_present keys off frame_seq — without
                                            // this, imported DMA-BUFs update the slot texture but
                                            // the host skips composite/present until a resize.
                                            p.frame_seq = p.frame_seq.wrapping_add(1);
                                        }
                                    }
                                }
                            }

                            #[cfg(target_os = "linux")]
                            {
                                let nest_cfg = crate::nest_config::get();
                                let stats_disabled = !nest_cfg.game_stats;
                                // 250ms matches plugin HUD flush; 100ms host push was
                                // enough traffic to climb anon RSS on its own (~13MB/min).
                                let stats_interval_ms: u64 = nest_cfg.stats_interval_ms.unwrap_or(250);
                                let stats_due = instance
                                    .last_stats_send
                                    .map(|t| {
                                        t.elapsed()
                                            >= std::time::Duration::from_millis(stats_interval_ms)
                                    })
                                    .unwrap_or(true);
                                let probe_enabled = instance.game_activity_probe.is_enabled();
                                let should_send_stats = !stats_disabled && stats_due;
                                let should_poll_probe = probe_enabled && stats_due;

                                if should_send_stats || should_poll_probe {
                                    instance.last_stats_send = Some(std::time::Instant::now());

                                    let game_activity = if should_poll_probe {
                                        let _ = instance.rendering_context.make_current();
                                        let primary_frame_counter = instance
                                            .primary_game_pane
                                            .as_ref()
                                            .and_then(|id| instance.panes.get(id))
                                            .and_then(|p| p.external_surface_slot.as_ref())
                                            .map(|slot| slot.lock().frame_counter);
                                        instance
                                            .game_activity_probe
                                            .poll_or_decay(&instance.gl, primary_frame_counter)
                                    } else {
                                        None
                                    };

                                    let mut emitted_activity = false;
                                    if should_send_stats {
                                        let game_stats = instance.primary_game_pane.as_ref()
                                            .and_then(|id| instance.panes.get(id))
                                            .and_then(|p| p.external_surface_slot.as_ref())
                                            .map(|slot| {
                                                let guard = slot.lock();
                                                let mut sorted = guard.rolling_present_ms.clone();
                                                if sorted.is_empty() {
                                                    sorted = guard.rolling_frametimes.clone();
                                                }
                                                sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                                                let pct_low = |p: f32| -> Option<f32> {
                                                    if sorted.is_empty() {
                                                        return None;
                                                    }
                                                    let idx = ((1.0 - p) * (sorted.len() as f32 - 1.0)).round() as usize;
                                                    let ft = sorted[idx.min(sorted.len() - 1)];
                                                    if ft > 0.0 { Some(1000.0 / ft) } else { None }
                                                };
                                                let commits_per_swap = guard.last_commits_per_swap;
                                                (
                                                    guard.present_fps.max(guard.current_fps),
                                                    guard.last_frame_time_ms,
                                                    guard.frame_counter,
                                                    guard.width,
                                                    guard.height,
                                                    pct_low(0.01),
                                                    pct_low(0.001),
                                                    guard.ingest_fps,
                                                    commits_per_swap,
                                                )
                                            });
                                        if let Some((
                                            fps,
                                            frametime_ms,
                                            total_frames,
                                            width,
                                            height,
                                            fps_1_low,
                                            fps_01_low,
                                            fps_ingest,
                                            commits_per_swap,
                                        )) = game_stats
                                        {
                                            // Always push — even fps==0 — so the HUD can show surface size
                                            // once frames exist (frame_counter > 0).
                                            if total_frames > 0 || fps > 0.0 || width > 0 {
                                                let refresh_hz =
                                                    instance.refresh_rate_millihertz as f32 / 1000.0;
                                                let activity =
                                                    crate::pacing::present_activity(instance);
                                                let mut payload = serde_json::json!({
                                                    "fps": fps,
                                                    "frametime_ms": frametime_ms,
                                                    "total_frames": total_frames,
                                                    "width": width,
                                                    "height": height,
                                                    "fps_1_low": fps_1_low,
                                                    "fps_01_low": fps_01_low,
                                                    "fps_ingest": fps_ingest,
                                                    "commits_per_swap": commits_per_swap,
                                                    "refresh_hz": refresh_hz,
                                                    "pacing_policy": crate::pacing::policy_label(instance.pacing_policy),
                                                    "pacing_activity": crate::pacing::activity_label(activity),
                                                    "soft_fifo": crate::pacing::fixed_software_fifo(instance),
                                                    "hold_cadence": crate::pacing::wants_fixed_hold_cadence(instance),
                                                });
                                                if let Some(ref signals) = game_activity {
                                                    payload["game_activity"] =
                                                        serde_json::json!(signals);
                                                    emitted_activity = true;
                                                }
                                                // Host IPC — not Servo WS. Routing stats through
                                                // the shell renderer (~10Hz) climbed anon RSS
                                                // (~15MB/min) via MozJS; nest-hotkey already
                                                // uses this path. Node listens on
                                                // atrium-forward-stats (same as the old shell hop).
                                                let stats_ch = crate::nest_config::ipc_channel("forward-stats");
                                                push_host_ipc(
                                                    &self.callback,
                                                    &uuid,
                                                    &stats_ch,
                                                    payload,
                                                );
                                            }
                                        }
                                    }
                                    if !emitted_activity {
                                        if let Some(signals) = game_activity {
                                            let activity_ch = crate::nest_config::ipc_channel("game-activity");
                                            push_host_ipc(
                                                &self.callback,
                                                &uuid,
                                                &activity_ch,
                                                serde_json::json!(signals),
                                            );
                                        }
                                    }
                                }
                            }

                            // 3. Evaluate Integrity against the COMMITTED target
                            let is_transaction_pending = instance.committed_layout.is_some();
                            let mut transaction_complete = false;

                            if let Some(committed) = &instance.committed_layout {
                                transaction_complete = true;
                                for (id, staged_pane) in &committed.panes {
                                    if staged_pane.visible {
                                        if let Some(pane) = instance.panes.get(id) {
                                            #[cfg(target_os = "linux")]
                                            if pane.external_wayland_server.is_some() {
                                                continue;
                                            }
                                            let target_size = ServoPhysicalSize::new(
                                                (staged_pane.rect.size.width as u32).max(1), 
                                                (staged_pane.rect.size.height as u32).max(1)
                                            );
                                            let current_ready = pane.ready_frame_size.unwrap_or(ServoPhysicalSize::new(0, 0));
                                            
                                            // Remotes + locals: flip only when every visible
                                            // pane has a frame at the committed size.
                                            if current_ready.width != target_size.width || current_ready.height != target_size.height {
                                                transaction_complete = false;
                                                break;
                                            }
                                            // For the very first spawn of a pane, hold the lock for 150ms 
                                            // to allow WebRender async texture and display list generation to finish.
                                            if !pane.is_remote {
                                                if let Some(first_time) = pane.first_frame_painted_time {
                                                    if first_time.elapsed() < std::time::Duration::from_millis(150) {
                                                        transaction_complete = false;
                                                        instance.window.request_redraw(); // Keep pumping the event loop
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            let mut _flip_occurred = false;

                            // 4. THE NUCLEAR GEOMETRY FLIP
                            if is_transaction_pending && transaction_complete {
                                if let Some(committed) = instance.committed_layout.take() {
                                    instance.active_layout = committed;
                                    if let Some(c_size) = instance.committed_window_size.take() {
                                        instance.active_window_size = c_size;
                                    }

                                    // Snapshot staged-ahead rects before we mutate panes
                                    // (continuous gutter may already be past this commit).
                                    let ahead: Vec<(String, euclid::default::Rect<i32>)> = instance
                                        .staged_layout
                                        .panes
                                        .iter()
                                        .filter_map(|(id, sp)| {
                                            let committed_rect = instance
                                                .active_layout
                                                .panes
                                                .get(id)
                                                .map(|c| c.rect)?;
                                            if sp.rect != committed_rect {
                                                Some((id.clone(), sp.rect))
                                            } else {
                                                None
                                            }
                                        })
                                        .collect();

                                    for (id, staged) in &instance.active_layout.panes {
                                        if let Some(p) = instance.panes.get_mut(id) {
                                            p.is_visible = staged.visible;
                                            p.last_physical_rect = staged.rect;
                                            p.first_frame_painted_time = None;
                                            if let Some((_, ahead_rect)) =
                                                ahead.iter().find(|(aid, _)| aid == id)
                                            {
                                                // Layout already moved past this flip — keep
                                                // stretching into the newer pending slot.
                                                p.pending_physical_rect = Some(*ahead_rect);
                                                p.is_resizing = true;
                                            } else {
                                                p.pending_physical_rect = None;
                                                p.is_resizing = false;
                                                // Next resize edge must re-seed from a live FBO.
                                                p.ghost_valid = false;
                                            }
                                        }
                                    }
                                    trace!("Rust: [Transaction] Nuclear Layout Swap Executed");
                                    _flip_occurred = true;
                                }
                            }

                            let is_transaction_pending = instance.committed_layout.is_some();
                            let mut pending_hides = std::collections::HashSet::new();
                            if let Some(committed) = &instance.committed_layout {
                                for (id, staged) in &committed.panes {
                                    if !staged.visible {
                                        pending_hides.insert(id.clone());
                                    }
                                }
                            }

                            // Idle parking: skip scene clear/bind + swapchain present when
                            // pane pixels and layout are unchanged. Skipping present is
                            // intentional — presenting would re-arm the Wayland frame
                            // callback and pin the host at display rate with no damage.
                            // (Hidden windows still present-only above to release callbacks.)
                            // Game-driven: present when panes damaged (commit → frame_seq).
                            // Gamescope stall fallback: still force present so steamcompmgr
                            // keeps scanning us out while the game is quiet.
                            #[cfg(target_os = "linux")]
                            let servo_ms = servo_t0
                                .map(|t| t.elapsed().as_secs_f32() * 1000.0)
                                .unwrap_or(0.0);
                            #[cfg(target_os = "linux")]
                            let needs_present = gl::scene_needs_present(
                                instance,
                                window_size,
                                _flip_occurred,
                                &pending_hides,
                            );
                            #[cfg(not(target_os = "linux"))]
                            let needs_present = gl::scene_needs_present(
                                instance,
                                window_size,
                                _flip_occurred,
                                &pending_hides,
                            );

                            if needs_present {
                                let active_w = instance.active_window_size.width.max(1);
                                let active_h = instance.active_window_size.height.max(1);

                                #[cfg(target_os = "linux")]
                                let overlay_has_unpresented_frame = overlay_painted
                                    || instance.panes.values().any(|p| {
                                        (p.is_visible || p.pending_visible)
                                            && Some(&p.id) != instance.primary_game_pane.as_ref()
                                            && p.frame_seq != p.last_presented_seq
                                    });
                                #[cfg(target_os = "linux")]
                                let skip_unswapped_recomposite = hold_unswapped_scene
                                    && instance.scene_tex.is_some()
                                    && !_flip_occurred
                                    && !instance.force_scene_repaint
                                    && instance.last_presented_window_size == Some(window_size)
                                    && !overlay_has_unpresented_frame
                                    && preflight_remote_frames.is_empty();
                                #[cfg(target_os = "linux")]
                                let mut hold_blit = skip_unswapped_recomposite
                                    || (crate::pacing::wants_fixed_hold_cadence(instance)
                                        && !crate::pacing::primary_has_unpresented_frame(instance)
                                        && !overlay_has_unpresented_frame
                                        && instance.scene_tex.is_some());
                                #[cfg(target_os = "linux")]
                                {
                                    instance.nest_capture_queue.poll_in_flight(&instance.gl);
                                    if instance.nest_capture_queue.has_pending() {
                                        hold_blit = false;
                                    }
                                    if instance.nest_capture_queue.has_in_flight()
                                        || instance.nest_capture_queue.has_pending()
                                    {
                                        instance.window.request_redraw();
                                    }
                                }
                                #[cfg(not(target_os = "linux"))]
                                let hold_blit = false;

                                #[cfg(target_os = "linux")]
                                let draw_t0 = Some(std::time::Instant::now());
                                gl::ensure_textures(instance, active_w, active_h);
                                let composite_remotes = if hold_blit {
                                    gl::CompositeRemoteResult::default()
                                } else {
                                    let res = gl::composite_panes_to_scene(
                                        instance,
                                        active_w,
                                        active_h,
                                        scale_factor,
                                        is_transaction_pending,
                                        transaction_complete,
                                        &pending_hides,
                                    );
                                    #[cfg(target_os = "linux")]
                                    if crate::pacing::fixed_software_fifo(instance) {
                                        instance.scene_ready_for_swap = true;
                                    }
                                    res
                                };
                                #[cfg(target_os = "linux")]
                                if let Some(t0) = draw_t0 {
                                    if !hold_blit {
                                        crate::pacing::note_composite_ms(
                                            t0.elapsed().as_secs_f32() * 1000.0,
                                        );
                                    }
                                }
                                let mut remotes_updated = composite_remotes.remotes_with_new_frames;
                                for id in preflight_remote_frames {
                                    if !remotes_updated.contains(&id) {
                                        remotes_updated.push(id);
                                    }
                                }
                                let mut cover_ready: Vec<(String, u64)> = composite_remotes
                                    .cover_ready_panes
                                    .into_iter()
                                    .map(|id| (id, 0u64))
                                    .collect();
                                for (id, seq) in preflight_cover_ready {
                                    if !cover_ready.iter().any(|(existing, _)| existing == &id) {
                                        cover_ready.push((id, seq));
                                    }
                                }

                                #[cfg(target_os = "linux")]
                                if pacing_diag {
                                    crate::pacing::set_frame_stages(crate::pacing::FrameStageMs {
                                        poll_ms,
                                        servo_ms,
                                        draw_ms: draw_t0
                                            .map(|t| t.elapsed().as_secs_f32() * 1000.0)
                                            .unwrap_or(0.0),
                                    });
                                }

                                let live_w = window_size.width.max(1) as i32;
                                let live_h = window_size.height.max(1) as i32;
                                let swapped =
                                    gl::blit_scene_to_window(instance, live_w, live_h, scale_factor);
                                // Throttled gamescope skips must not ack — otherwise Servo/panes
                                // think the frame scanned out and we stall on black forever.
                                if swapped {
                                    gl::ack_presented_scene(instance, window_size);
                                    // Nested clients pace to real host presents only.
                                    #[cfg(target_os = "linux")]
                                    let jit_release_at_ns =
                                        crate::pacing::compute_frame_done_release_ns(instance);
                                    #[cfg(target_os = "linux")]
                                    let retire_t0 = pacing_diag.then(std::time::Instant::now);
                                    #[cfg(target_os = "linux")]
                                    if let Some(ref ws) = instance.nested_compositor {
                                        let mut server = ws.lock();
                                        // A new seq retires every older wl_buffer in this
                                        // present, after the fence that covers its last
                                        // sample. Hold presents (nothing awaiting) send a
                                        // frame callback and keep the one pinned buffer.
                                        // Releases are queued before the frame callback so
                                        // a double-buffered client has a free buffer when
                                        // wl_callback.done runs.
                                        let presented = server.take_frames_awaiting_present();
                                        let retire = !presented.is_empty();
                                        let retire_ok =
                                            !retire || gl::wait_retired_sample_fence(&instance.gl);
                                        if retire_ok {
                                            for (surface_id, seq) in presented {
                                                server.note_frame_presented(surface_id, seq);
                                            }
                                            // Callback after the retire fence, scheduled JIT on
                                            // the Wayland thread to align input poll with frame start.
                                            server.schedule_frame_done(jit_release_at_ns);
                                        } else {
                                            server.restore_frames_awaiting_present(presented);
                                        }
                                        // Always promote current_fence -> retired_fence on a real
                                        // swap, even if wait_retired_sample_fence timed out, so a
                                        // transient GPU hang cannot freeze explicit sync.
                                        gl::promote_vsync_sample_fence(&instance.gl);
                                        // Gamescope Fixed: keep previous dmabuf through the
                                        // spare vblank. Next commit retires it via the slot.
                                        if !crate::pacing::defer_nest_buffer_release(instance) {
                                            server.release_previous_buffer();
                                        }
                                    }
                                    #[cfg(target_os = "linux")]
                                    let retire_ms = retire_t0
                                        .map(|t| t.elapsed().as_secs_f32() * 1000.0)
                                        .unwrap_or(0.0);
                                    // Post-swap HUD/Servo paint: paint at most 1 *visible* Servo pane
                                    // when refresh-adaptive budget remains, or once deferred past
                                    // POST_SWAP_OVERLAY_MAX_DEFER_MS so slow swaps cannot starve
                                    // steady HUD updates (e.g. 4 Hz telemetry).
                                    #[cfg(target_os = "linux")]
                                    let post_servo_t0 = pacing_diag.then(std::time::Instant::now);
                                    if defer_servo_post_swap {
                                        #[cfg(target_os = "linux")]
                                        let budget_ok = {
                                            let min_budget_ms =
                                                crate::pacing::compute_post_swap_overlay_min_budget_ms(
                                                    instance.refresh_rate_millihertz,
                                                );
                                            !crate::pacing::soft_fifo_enforced(instance)
                                                || crate::pacing::soft_fifo_budget_ms()
                                                    .map_or(true, |ms| ms >= min_budget_ms)
                                        };
                                        #[cfg(not(target_os = "linux"))]
                                        let budget_ok = true;
                                        let max_defer = std::time::Duration::from_millis(
                                            crate::pacing::POST_SWAP_OVERLAY_MAX_DEFER_MS,
                                        );
                                        let mut post_painted = false;
                                        for p in instance.panes.values_mut() {
                                            let overdue = p
                                                .needs_repaint_since
                                                .is_some_and(|t| t.elapsed() >= max_defer);
                                            if !p.is_remote
                                                && (p.is_visible || p.pending_visible)
                                                && p.needs_repaint
                                                && (budget_ok || overdue)
                                            {
                                                if paint_servo_pane(p, &instance.gl) {
                                                    post_painted = true;
                                                    break;
                                                }
                                            }
                                        }
                                        if post_painted {
                                            let _ = instance.rendering_context.make_current();
                                        }
                                    }
                                    #[cfg(target_os = "linux")]
                                    if pacing_diag {
                                        let post_servo_ms = post_servo_t0
                                            .map(|t| t.elapsed().as_secs_f32() * 1000.0)
                                            .unwrap_or(0.0);
                                        if retire_ms >= 3.0 || post_servo_ms >= 4.0 {
                                            nest_host_diag(&format!(
                                                "post-swap stall retire={retire_ms:.2}ms post_servo={post_servo_ms:.2}ms"
                                            ));
                                        }
                                    }
                                } else if gl::take_present_held() {
                                    #[cfg(target_os = "linux")]
                                    crate::pacing::note_jit_vblank_miss();
                                    // Flip missed this vblank. Keep `scene_ready_for_swap` set
                                    // so the next vblank swaps this frame instead of overwriting
                                    // it. Release only buffers older than the one on screen, and
                                    // only send FrameDone if no newly-popped frame is waiting
                                    // (so we don't pull the game +1 frame out of phase).
                                    #[cfg(target_os = "linux")]
                                    if let Some(ref ws) = instance.nested_compositor {
                                        if gl::wait_retired_sample_fence(&instance.gl) {
                                            let now_ms = (std::time::SystemTime::now()
                                                .duration_since(std::time::UNIX_EPOCH)
                                                .unwrap_or_default()
                                                .as_millis()
                                                & 0xFFFFFFFF)
                                                as u32;
                                            let server = ws.lock();
                                            server.release_retired_holds();
                                            if !server.has_frames_awaiting_present() {
                                                server.notify_frame_done(now_ms);
                                            }
                                        }
                                    }
                                }

                                // Gamescope steamcompmgr only focuses windows with commits
                                // (window_has_commits). Log presents so we can tell "painting
                                // but not scanned out" vs "not painting at all".
                                #[cfg(target_os = "linux")]
                                if swapped && is_gamescope_session() {
                                    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
                                    static PRESENT_COUNT: AtomicU64 = AtomicU64::new(0);
                                    let n = PRESENT_COUNT.fetch_add(1, AtomicOrdering::Relaxed) + 1;
                                    if n <= 5 || n % 120 == 0 {
                                        nest_host_diag(&format!(
                                            "host present #{n} size={}x{} focused={} occluded={}",
                                            live_w,
                                            live_h,
                                            instance.os_focused,
                                            instance.os_occluded
                                        ));
                                    }
                                }

                                // Timing already applied at RedrawRequested entry; keep Vsync
                                // pull-model while focused + viewable, or while awaiting respawn.
                                // Gamescope rarely delivers Focused(true) — still drive nested vsync.
                                if window_is_viewable(instance) {
                                    let presentation_time_ns = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .map(|d| d.as_nanos() as u64)
                                        .unwrap_or(0);
                                    #[cfg(target_os = "linux")]
                                    let force_vsync = is_gamescope_session();
                                    #[cfg(not(target_os = "linux"))]
                                    let force_vsync = false;
                                    for pane_id in &remotes_updated {
                                        if let Some(pane) = instance.panes.get(pane_id) {
                                            if force_vsync
                                                || instance.os_focused
                                                || pane.await_host_composited_frame
                                            {
                                                if let Some(fd) = pane.remote_input_fd {
                                                    let surface_id = format!("{}:{}", uuid, pane_id);
                                                    send_remote_vsync(
                                                        fd,
                                                        &surface_id,
                                                        presentation_time_ns,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }

                                // Notify JS only after the host has the fresh pixels in GL —
                                // FramePublished alone still leaves the prior life's texture up.
                                for (pane_id, pub_seq) in &cover_ready {
                                    if let Ok(msg) = rmp_serde::encode::to_vec(&serde_json::json!({
                                        "event": "remote-frame-composited",
                                        "window_id": uuid,
                                        "pane_id": pane_id,
                                        "pub_seq": pub_seq,
                                    })) {
                                        let mut wrapped = Vec::with_capacity(msg.len() + 1);
                                        wrapped.push(MSG_TYPE_DATA);
                                        wrapped.extend(msg);
                                        self.callback.call(
                                            (uuid.clone(), vec![wrapped.into()]),
                                            ThreadsafeFunctionCallMode::NonBlocking,
                                        );
                                    }
                                }
                            } else {
                                trace!("Rust: [Lifecycle] RedrawRequested skip present (no damage)");
                                #[cfg(target_os = "linux")]
                                if crate::pacing::soft_fifo_enforced(instance)
                                    && !instance.scene_ready_for_swap
                                {
                                    crate::pacing::clear_soft_fifo_gate_publish();
                                }
                                // Do NOT FrameDone on skip — that free-runs nested clients.
                                #[cfg(target_os = "linux")]
                                if pacing_diag
                                    && crate::pacing::vrr_requires_primary_damage(instance)
                                {
                                    if let Some(line) = crate::pacing::note_vrr_skip_present() {
                                        nest_host_diag(line);
                                    }
                                }
                            }

                            #[cfg(target_os = "linux")]
                            nest_finish_nested_redraw(instance, nested_gen_at_start);
                            #[cfg(target_os = "linux")]
                            {
                                let more_vsync = instance
                                    .nested_compositor
                                    .as_ref()
                                    .is_some_and(|ws| ws.lock().vsync_frames_waiting());
                                if more_vsync {
                                    instance.window.request_redraw();
                                }
                            }

                            // LOCK STEP: clear busy only after the nuclear flip lands.
                            // Always re-run layout dispatch afterward: paint may have just
                            // cleared `needs_repaint`, which was blocking `webview.resize()`
                            // when the transaction opened. Without this, dock toggles against
                            // a continuously animating WebGL pane freeze on a stretched ghost
                            // until some other IPC (e.g. palette) calls recalculate_layout.
                            if instance.committed_layout.is_none() {
                                for pane in instance.panes.values_mut() {
                                    pane.servo_busy = false;
                                }
                            }
                            let window_size = instance.window.inner_size();
                            let scale_factor = instance.window.scale_factor() as f32;
                            instance.recalculate_layout(window_size, scale_factor);

                            trace!("Rust: [Lifecycle] RedrawRequested DONE");
                        }
                        } // viewable
                    },            WindowEvent::Resized(size) => {
                let scale_factor = instance.window.scale_factor() as f32;
                instance.zero_size = size.width == 0 || size.height == 0;
                sync_minimized_from_os(instance);
                apply_refresh_policy(instance);

                if let Some(mut active) = instance.active_select.take() {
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
                    }
                    if let Ok(msg) = rmp_serde::encode::to_vec(&serde_json::json!({
                        "event": "select-element-close",
                        "window_id": uuid,
                    })) {
                        if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                            let _ = proxy.send_event(EngineCommand::IpcMessage(uuid.clone(), msg));
                        }
                    }
                }
                
                // 1. Guard against feedback loops: only process if size actually changed
                // (Using a small threshold for floating point stability)
                if let Some(state) = APP_STATE.get() {
                    if let Ok(mut s) = state.lock() {
                        if let Some(metadata) = s.window_metadata.get_mut(&uuid) {
                            let last_size = metadata.last_window_size.unwrap_or(winit::dpi::PhysicalSize::new(0, 0));
                            if last_size == size {
                                return;
                            }
                            metadata.last_window_size = Some(size);
                        }
                    }
                }

                info!("Rust: Resized to {}x{}", size.width, size.height);

                instance.recalculate_layout(size, scale_factor);

                // Never call surfman set_window under gamescope — CreatePlatformWindowSurface
                // returns EGL_NO_SURFACE and asserts. resize_bound_surface is safe.
                instance.rendering_context.resize(size);
                #[cfg(target_os = "linux")]
                if is_gamescope_session() {
                    // No sync present on resize — extra DRI3 swaps outside RedrawRequested
                    // flood the 2-buffer ring. Re-assert interval and wake for a paced redraw.
                    let _ = instance.rendering_context.make_current();
                    nest_set_egl_swap_interval(0);
                    nest_host_diag(&format!(
                        "gamescope resize: bound surface {}x{} (redraw only, no sync present)",
                        size.width, size.height
                    ));
                } else {
                    // Desktop: stretch last scene immediately to avoid resize flash.
                    let live_w = size.width.max(1) as i32;
                    let live_h = size.height.max(1) as i32;
                    gl::blit_scene_to_window(instance, live_w, live_h, scale_factor);
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let live_w = size.width.max(1) as i32;
                    let live_h = size.height.max(1) as i32;
                    gl::blit_scene_to_window(instance, live_w, live_h, scale_factor);
                }

                instance.window.request_redraw();

                let mut msg = Vec::new();
                let logical_w = size.width as f32 / scale_factor;
                let logical_h = size.height as f32 / scale_factor;
                
                info!("Rust: Sending 'resized' event to JS: {}x{} (Logical: {}x{})", size.width, size.height, logical_w, logical_h);
                
                if rmp_serde::encode::write(&mut msg, &serde_json::json!({
                    "event": "resized",
                    "window_id": uuid,
                    "width": size.width,
                    "height": size.height,
                    "scale_factor": scale_factor,
                    "logicalWidth": logical_w,
                    "logicalHeight": logical_h,
                    "maximized": instance.window.is_maximized()
                })).is_ok() {
                        let mut wrapped = Vec::with_capacity(msg.len() + 1);
                        wrapped.push(MSG_TYPE_DATA);
                        wrapped.extend(msg);
                        self.callback.call((uuid.clone(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                }
            },
                    WindowEvent::CursorMoved { position, .. } => {
                        #[cfg(target_os = "linux")]
                        if nest_in_overlay_input_mode(instance) {
                            if !instance.os_focused && is_gamescope_session() {
                                instance.os_focused = true;
                                nest_sync_evdev_touch_capture(instance);
                            }
                            if instance.active_gutter_drag.is_none()
                                && !instance.is_mouse_down
                                && crate::evdev_touch::is_pointer_suppressed(
                                    crate::pacing::clock_monotonic_ns(),
                                )
                            {
                                return;
                            }
                        }

                        let point = Point2D::new(position.x as f32, position.y as f32);
                        instance.last_mouse_pos = point;
                        let scale_factor = instance.window.scale_factor() as f32;

                        // Active gutter drag: stash total Δ for the redraw tick; no pane routing.
                        if let Some(ref drag) = instance.active_gutter_drag {
                            let main = match drag.axis {
                                Axis::Horizontal => point.x,
                                Axis::Vertical => point.y,
                            };
                            let raw = (main - drag.start_cursor_main).round() as i32;
                            instance.pending_gutter_delta = Some(raw);
                            let icon = match drag.axis {
                                Axis::Horizontal => winit::window::CursorIcon::ColResize,
                                Axis::Vertical => winit::window::CursorIcon::RowResize,
                            };
                            instance.window.set_cursor(icon);
                            instance.window.request_redraw();
                            return;
                        }

                        if !instance.game_mode
                            && overlay_resize_handle_cursor(instance, point, scale_factor)
                        {
                            return;
                        }

                        #[cfg(target_os = "linux")]
                        if instance.game_mode {
                            // While host-grabbed, only DeviceEvent::MouseMotion (relative) feeds
                            // the game. Forwarding absolute CursorMoved too doubles aim / jelly.
                            if instance.host_pointer_grabbed {
                                return;
                            }
                            let game_motion = instance.primary_game_pane.as_ref().and_then(|game_id| {
                                let pane = instance.panes.get(game_id)?;
                                let input = pane.external_wayland_input.as_ref()?;
                                let (tx, ty) =
                                    nest_pointer_coords(instance, pane, point, scale_factor);
                                Some((game_id.clone(), input.clone(), tx, ty))
                            });
                            if let Some((game_id, input, tx, ty)) = game_motion {
                                input.send_pointer_motion_to_pane(&game_id, tx, ty);
                                // Re-wear game shoes when a host grip cleared nested_cursor_applied
                                // (nest_sync on nested_cursor would restore stale Discord ColResize).
                                if !instance.nested_cursor_applied {
                                    nest_wear_game_pointer_shoes(instance, Some(event_loop));
                                }
                                return;
                            }
                        }

                        #[cfg(target_os = "linux")]
                        if nest_in_overlay_input_mode(instance) {
                            nest_note_input_device(
                                instance,
                                &self.callback,
                                &uuid,
                                "mouse",
                            );
                            nest_route_cursor_moved(
                                instance,
                                event_loop,
                                &uuid,
                                point,
                                scale_factor,
                            );
                            return;
                        }
                        
                        // If mouse is down, route exclusively to the pane that received the Down event
                        if instance.is_mouse_down {
                            if let Some(pane_id) = &instance.last_mouse_down_pane_id {
                                #[cfg(target_os = "linux")]
                                let drag_layout = instance.panes.get(pane_id).map(|p| {
                                    (
                                        nest_pane_hit_rect(instance, p, scale_factor),
                                        p.external_wayland_input.as_ref().map(|input| {
                                            let (tx, ty) =
                                                nest_pointer_coords(instance, p, point, scale_factor);
                                            (input.clone(), tx, ty)
                                        }),
                                    )
                                });
                                #[cfg(target_os = "linux")]
                                if let Some((_, Some((input, tx, ty)))) = drag_layout.as_ref() {
                                    input.send_pointer_motion_to_pane(pane_id, *tx, *ty);
                                    return;
                                }
                                if let Some(pane) = instance.panes.get_mut(pane_id) {
                                    #[cfg(target_os = "linux")]
                                    let (px, py, pw, ph) = drag_layout
                                        .as_ref()
                                        .map(|(r, _)| *r)
                                        .unwrap_or_else(|| pane.input_physical_rect(scale_factor));
                                    #[cfg(not(target_os = "linux"))]
                                    let (px, py, pw, ph) = pane.input_physical_rect(scale_factor);
                                    let mut translated_point: Point2D<f32, DevicePixel> =
                                        Point2D::new(point.x - px, point.y - py);
                                    if pane.is_remote {
                                        if let Some(fd) = pane.remote_input_fd {
                                            let surface_id = format!("{}:{}", uuid, pane.id);
                                            let msg = serde_json::json!({
                                                "type": "Input",
                                                "event": {
                                                    "kind": "MouseMove",
                                                    "surface_id": surface_id,
                                                    "generation": 1,
                                                    "x": translated_point.x,
                                                    "y": translated_point.y,
                                                    "modifiers": instance.modifiers.bits(),
                                                }
                                            }).to_string();
                                            forward_remote_input(fd, &msg);
                                        }
                                    } else {
                                        pane.webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
                                            servo::WebViewPoint::Device(translated_point)
                                        )));
                                    }
                                    return;
                                }
                            }
                        }

                        // Overlay / scrollbar beat gutters; then gutter hover; else pane hit.
                        let overlay_blocks = {
                            let mut sorted: Vec<_> = instance.panes.values().collect();
                            sorted.sort_by_key(|p| -p.z_index);
                            sorted.into_iter().any(|p| {
                                if !is_gutter_blocking_overlay(instance, p) {
                                    return false;
                                }
                                let (px, py, pw, ph) = p.input_physical_rect(scale_factor);
                                let rect = euclid::Rect::new(
                                    euclid::Point2D::new(px, py),
                                    euclid::Size2D::new(pw, ph),
                                );
                                rect.contains(point)
                            })
                        };

                        if !overlay_blocks {
                            if let Some(g) = hit_test_gutters(
                                &instance.gutters,
                                euclid::default::Point2D::new(point.x, point.y),
                            ) {
                                if !point_in_trailing_scrollbar(instance, g, point, scale_factor) {
                                    let left_id = g.left_id.clone();
                                    let right_id = g.right_id.clone();
                                    let axis = g.axis;
                                    enter_gutter_hover(instance, &uuid, &left_id, &right_id);
                                    let icon = match axis {
                                        Axis::Horizontal => winit::window::CursorIcon::ColResize,
                                        Axis::Vertical => winit::window::CursorIcon::RowResize,
                                    };
                                    instance.window.set_cursor(icon);
                                    instance.in_resize_border = false;
                                    return;
                                }
                            }
                        }

                        if instance.gutter_hover.is_some() {
                            clear_gutter_hover_state(instance);
                        }

                        // Hit-test resize directions first
                        if instance.frameless {
                            let mut hovered_pane = None;
                            let mut sorted_panes: Vec<_> = instance.panes.values().collect();
                            sorted_panes.sort_by_key(|p| -p.z_index); // Reverse Z for hit-testing

                            for pane in sorted_panes {
                                if !pane_accepts_pointer_input(pane) { continue; }
                                let (px, py, pw, ph) = pane.input_physical_rect(scale_factor);
                                let rect = euclid::Rect::new(euclid::Point2D::new(px, py), euclid::Size2D::new(pw, ph));

                                if rect.contains(point) {
                                    hovered_pane = Some(pane);
                                    break;
                                }
                            }
                            
                            if let Some(pane) = hovered_pane {
                                instance.hover_pane_id = Some(pane.id.clone());
                                // Unified physical coordinate translation
                                let (px, py, _pw, _ph) = pane.input_physical_rect(scale_factor);
                                let translated_point: Point2D<f32, DevicePixel> =
                                    Point2D::new(point.x - px, point.y - py);

                                 // SHADOWING: Check no-drag regions first.
                                 let mut hit_no_drag = false;
                                 for no_drag_region in &pane.no_drag_regions {
                                     if no_drag_region.contains(translated_point) {
                                         hit_no_drag = true;
                                         break;
                                     }
                                 }
                                 
                                 let mut hit_drag = false;
                                 if !hit_no_drag {
                                     for region in &pane.drag_regions {
                                         if region.contains(translated_point) {
                                             hit_drag = true;
                                             break;
                                         }
                                     }
                                 }
                                
                                // Frameless host edge-resize — never when nest owns the window
                                // (gamescope/atrium); that path is what resurfaced the corner cursor.
                                let resize_cursor = if instance.frameless
                                    && !nest_owns_host_window(instance)
                                {
                                    let size = instance.window.inner_size();
                                    let x = position.x;
                                    let y = position.y;
                                    let w = size.width as f64;
                                    let h = size.height as f64;
                                    let border = (6.0_f64 * f64::from(scale_factor)).round().max(4.0);

                                    if x < border && y < border {
                                        Some(CursorIcon::NwResize)
                                    } else if x > w - border && y < border {
                                        Some(CursorIcon::NeResize)
                                    } else if x < border && y > h - border {
                                        Some(CursorIcon::SwResize)
                                    } else if x > w - border && y > h - border {
                                        Some(CursorIcon::SeResize)
                                    } else if x < border {
                                        Some(CursorIcon::WResize)
                                    } else if x > w - border {
                                        Some(CursorIcon::EResize)
                                    } else if y < border {
                                        Some(CursorIcon::NResize)
                                    } else if y > h - border {
                                        Some(CursorIcon::SResize)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
                                
                                if let Some(icon) = resize_cursor {
                                    instance.window.set_cursor(icon);
                                    instance.in_resize_border = true;
                                } else {
                                    if instance.in_resize_border {
                                        instance.window.set_cursor(winit::window::CursorIcon::Default);
                                        instance.in_resize_border = false;
                                    }
                                    if hit_drag {
                                        instance.window.set_cursor(winit::window::CursorIcon::Move);
                                    }
                                }

                                // Route MouseMove to the hovered pane with translated physical coordinates
                                let (px, py, pw, ph) = pane.input_physical_rect(scale_factor);
                                let mut translated_point: Point2D<f32, DevicePixel> =
                                    Point2D::new(point.x - px, point.y - py);

                                #[cfg(target_os = "linux")]
                                if let Some(ref input) = pane.external_wayland_input {
                                    input.send_pointer_motion_to_pane(
                                        &pane.id,
                                        translated_point.x as f64,
                                        translated_point.y as f64,
                                    );
                                } else if let Some(ref ws) = pane.external_wayland_server {
                                    let server = ws.lock();
                                    server.send_pointer_motion_to_pane(
                                        &pane.id,
                                        translated_point.x as f64,
                                        translated_point.y as f64,
                                    );
                                } else if pane.is_remote {
                                    if let Some(fd) = pane.remote_input_fd {
                                        let surface_id = format!("{}:{}", uuid, pane.id);
                                        let msg = format!(
                                            "{{\"type\":\"Input\",\"event\":{{\"kind\":\"MouseMove\",\"surface_id\":\"{}\",\"generation\":1,\"x\":{},\"y\":{},\"modifiers\":0}}}}",
                                            surface_id, translated_point.x, translated_point.y
                                        );
                                        forward_remote_input(fd, &msg);
                                    }
                                } else {
                                    pane.webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
                                        servo::WebViewPoint::Device(translated_point)
                                    )));
                                }
                                #[cfg(not(target_os = "linux"))]
                                {
                                    let _ = (pw, ph);
                                    pane.webview.notify_input_event(InputEvent::MouseMove(
                                        MouseMoveEvent::new(servo::WebViewPoint::Device(
                                            translated_point,
                                        )),
                                    ));
                                }
                            }
                        } else {
                            let hovered_pane = {
                                #[cfg(target_os = "linux")]
                                {
                                    hit_test_pointer_pane(instance, point, scale_factor, false)
                                }
                                #[cfg(not(target_os = "linux"))]
                                {
                                    let mut sorted_panes: Vec<_> = instance.panes.values().collect();
                                    sorted_panes.sort_by_key(|p| -p.z_index);
                                    sorted_panes.into_iter().find(|pane| {
                                        if !pane_accepts_pointer_input(pane) {
                                            return false;
                                        }
                                        let (px, py, pw, ph) = pane.input_physical_rect(scale_factor);
                                        let rect = euclid::Rect::new(
                                            euclid::Point2D::new(px, py),
                                            euclid::Size2D::new(pw, ph),
                                        );
                                        rect.contains(point)
                                    })
                                }
                            };
                            if let Some(hover_id) =
                                hovered_pane.map(|p| p.id.clone())
                            {
                                #[cfg(target_os = "linux")]
                                {
                                    let external_motion = instance.panes.get(&hover_id).and_then(|pane| {
                                        pane.external_wayland_input.as_ref().map(|input| {
                                            let (tx, ty) =
                                                nest_pointer_coords(instance, pane, point, scale_factor);
                                            (input.clone(), tx, ty)
                                        })
                                    });
                                    if let Some((input, tx, ty)) = external_motion {
                                        input.send_pointer_motion_to_pane(&hover_id, tx, ty);
                                        instance.hover_pane_id = Some(hover_id.clone());
                                        instance.active_pane_id = hover_id;
                                        return;
                                    }
                                }
                                if let Some(pane) = instance.panes.get(&hover_id) {
                                    let (px, py, pw, ph) =
                                        nest_pane_hit_rect(instance, pane, scale_factor);
                                    let mut translated_point =
                                        Point2D::new(point.x - px, point.y - py);
                                    if pane.is_remote {
                                        if let Some(fd) = pane.remote_input_fd {
                                            let surface_id = format!("{}:{}", uuid, pane.id);
                                            let msg = serde_json::json!({
                                                "type": "Input",
                                                "event": {
                                                    "kind": "MouseMove",
                                                    "surface_id": surface_id,
                                                    "generation": 1,
                                                    "x": translated_point.x,
                                                    "y": translated_point.y,
                                                    "modifiers": instance.modifiers.bits(),
                                                }
                                            })
                                            .to_string();
                                            forward_remote_input(fd, &msg);
                                        }
                                    } else {
                                        pane.webview.notify_input_event(InputEvent::MouseMove(
                                            MouseMoveEvent::new(servo::WebViewPoint::Device(
                                                translated_point,
                                            )),
                                        ));
                                    }
                                }
                                instance.hover_pane_id = Some(hover_id);
                            }
                        }
                    },
                    WindowEvent::MouseInput { state, button, .. } => {
                        let is_pressed = state == winit::event::ElementState::Pressed;
                        #[cfg(target_os = "linux")]
                        if nest_in_overlay_input_mode(instance) {
                            if !instance.os_focused && is_gamescope_session() {
                                instance.os_focused = true;
                                nest_sync_evdev_touch_capture(instance);
                            }
                            if crate::evdev_touch::is_pointer_suppressed(
                                crate::pacing::clock_monotonic_ns(),
                            ) && (is_pressed || !instance.is_mouse_down)
                            {
                                return;
                            }
                        }
                        if is_pressed {
                            instance
                                .pressed_mouse_buttons
                                .retain(|(b, _)| *b != button);
                            if let Some(ref target_id) = instance.last_mouse_down_pane_id {
                                instance
                                    .pressed_mouse_buttons
                                    .push((button, target_id.clone()));
                            }
                            instance.is_mouse_down = true;
                        } else {
                            instance
                                .pressed_mouse_buttons
                                .retain(|(b, _)| *b != button);
                            instance.is_mouse_down = !instance.pressed_mouse_buttons.is_empty();
                        }
                        let scale_factor = instance.window.scale_factor() as f32;

                        #[cfg(target_os = "linux")]
                        if instance.game_mode {
                            let evdev = winit_mouse_button_evdev(button);
                            // While grabbed & evdev_mouse is supplying hardware mouse motion,
                            // evdev_mouse also emits BTN_LEFT..=BTN_TASK atomically with delta.
                            if instance.host_pointer_grabbed
                                && crate::evdev_mouse::is_supplying_mouse()
                                && (0x110..=0x117).contains(&evdev)
                            {
                                return;
                            }
                            if let Some(ref game_id) = instance.primary_game_pane {
                                if let Some(pane) = instance.panes.get(game_id) {
                                    if let Some(ref input) = pane.external_wayland_input {
                                        let (x, y) = nest_pointer_coords(
                                            instance,
                                            pane,
                                            instance.last_mouse_pos,
                                            scale_factor,
                                        );
                                        input.send_pointer_button_to_pane(
                                            game_id,
                                            x,
                                            y,
                                            evdev,
                                            is_pressed,
                                        );
                                        return;
                                    } else if let Some(ref ws) = pane.external_wayland_server {
                                        let (x, y) = nest_pointer_coords(
                                            instance,
                                            pane,
                                            instance.last_mouse_pos,
                                            scale_factor,
                                        );
                                        ws.lock().send_pointer_button_to_pane(
                                            game_id,
                                            x,
                                            y,
                                            evdev,
                                            is_pressed,
                                        );
                                        return;
                                    }
                                }
                            }
                        }

                        #[cfg(target_os = "linux")]
                        if nest_in_overlay_input_mode(instance) {
                            if overlay_resize_handle_button(
                                instance,
                                instance.last_mouse_pos,
                                scale_factor,
                                is_pressed,
                                button,
                            ) {
                                return;
                            }
                            nest_route_mouse_button(
                                instance,
                                event_loop,
                                &uuid,
                                button,
                                is_pressed,
                                scale_factor,
                            );
                            return;
                        }

                        if overlay_resize_handle_button(
                            instance,
                            instance.last_mouse_pos,
                            scale_factor,
                            is_pressed,
                            button,
                        ) {
                            return;
                        }

                        // Gutter release — keep current geometry (do not revert).
                        if !is_pressed && instance.active_gutter_drag.is_some() {
                            if instance.flush_pending_gutter_drag(scale_factor) {
                                let physical_size = instance.window.inner_size();
                                instance.recalculate_layout(physical_size, scale_factor);
                            }
                            instance.active_gutter_drag = None;
                            instance.pending_gutter_delta = None;
                            return;
                        }

                        // Gutter press — start drag from snapshot; overlays/scrollbars win.
                        if is_pressed && button == winit::event::MouseButton::Left {
                            let point = instance.last_mouse_pos;
                            let overlay_blocks = {
                                let mut sorted: Vec<_> = instance.panes.values().collect();
                                sorted.sort_by_key(|p| -p.z_index);
                                sorted.into_iter().any(|p| {
                                    if !is_gutter_blocking_overlay(instance, p) {
                                        return false;
                                    }
                                    let (px, py, pw, ph) = p.input_physical_rect(scale_factor);
                                    let rect = euclid::Rect::new(
                                        euclid::Point2D::new(px, py),
                                        euclid::Size2D::new(pw, ph),
                                    );
                                    rect.contains(point)
                                })
                            };
                            if !overlay_blocks {
                                let gutter_hit = hit_test_gutters(
                                    &instance.gutters,
                                    euclid::default::Point2D::new(point.x, point.y),
                                )
                                .filter(|g| {
                                    !point_in_trailing_scrollbar(instance, g, point, scale_factor)
                                })
                                .cloned();
                                if let Some(g) = gutter_hit {
                                    let cursor_main = match g.axis {
                                        Axis::Horizontal => point.x,
                                        Axis::Vertical => point.y,
                                    };
                                    if let Some(drag) =
                                        begin_gutter_drag(&instance.layout_root, &g, cursor_main)
                                    {
                                        let axis = g.axis;
                                        enter_gutter_hover(
                                            instance,
                                            &uuid,
                                            &drag.left_id,
                                            &drag.right_id,
                                        );
                                        instance.last_mouse_down_pane_id = None;
                                        instance.active_gutter_drag = Some(drag);
                                        instance.pending_gutter_delta = Some(0);
                                        let icon = match axis {
                                            Axis::Horizontal => {
                                                winit::window::CursorIcon::ColResize
                                            }
                                            Axis::Vertical => {
                                                winit::window::CursorIcon::RowResize
                                            }
                                        };
                                        instance.window.set_cursor(icon);
                                        return;
                                    }
                                }
                            }
                        }

                        if is_pressed {
                            if let Some(_) = &instance.active_select {
                                let overlay_pane = instance.panes.get("__lotus_select_overlay");
                                let is_inside_overlay = overlay_pane.map(|p| {
                                    if !pane_accepts_pointer_input(p) { return false; }
                                    let (px, py, pw, ph) = p.input_physical_rect(scale_factor);
                                    let rect = euclid::Rect::new(euclid::Point2D::new(px, py), euclid::Size2D::new(pw, ph));
                                    rect.contains(instance.last_mouse_pos)
                                }).unwrap_or(false);

                                if !is_inside_overlay {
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
                                        instance.recalculate_layout(physical_size, scale_factor);
                                        instance.window.request_redraw();
                                    }
                                    if let Ok(msg) = rmp_serde::encode::to_vec(&serde_json::json!({
                                        "event": "select-element-close",
                                        "window_id": uuid,
                                    })) {
                                        if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                                            let _ = proxy.send_event(EngineCommand::IpcMessage(uuid.clone(), msg));
                                        }
                                    }
                                    return;
                                }
                            }
                        }
                        
                        let action = match state {
                            winit::event::ElementState::Pressed => MouseButtonAction::Down,
                            winit::event::ElementState::Released => MouseButtonAction::Up,
                        };
                        let servo_button = match button {
                            winit::event::MouseButton::Left => ServoMouseButton::Primary,
                            winit::event::MouseButton::Right => ServoMouseButton::Secondary,
                            winit::event::MouseButton::Middle => ServoMouseButton::Auxiliary,
                            winit::event::MouseButton::Back => ServoMouseButton::Back,
                            winit::event::MouseButton::Forward => ServoMouseButton::Forward,
                            winit::event::MouseButton::Other(v) => ServoMouseButton::Other(v),
                        };

                        let target_pane_id = if !is_pressed {
                            instance.last_mouse_down_pane_id.take()
                        } else {
                            let found_id = {
                                #[cfg(target_os = "linux")]
                                {
                                    hit_test_pointer_pane(
                                        instance,
                                        instance.last_mouse_pos,
                                        scale_factor,
                                        false,
                                    )
                                    .map(|p| p.id.clone())
                                }
                                #[cfg(not(target_os = "linux"))]
                                {
                                    let mut sorted_panes: Vec<_> = instance.panes.values().collect();
                                    sorted_panes.sort_by_key(|p| -p.z_index);
                                    sorted_panes.into_iter().find_map(|pane| {
                                        if !pane_accepts_pointer_input(pane) {
                                            return None;
                                        }
                                        let (px, py, pw, ph) = pane.input_physical_rect(scale_factor);
                                        let rect = euclid::Rect::new(
                                            euclid::Point2D::new(px, py),
                                            euclid::Size2D::new(pw, ph),
                                        );
                                        if rect.contains(instance.last_mouse_pos) {
                                            Some(pane.id.clone())
                                        } else {
                                            None
                                        }
                                    })
                                }
                            };
                            if is_pressed {
                                instance.last_mouse_down_pane_id = found_id.clone();
                            }
                            found_id
                        };

                        if let Some(pane_id) = target_pane_id {
                            let nest_owns = nest_owns_host_window(instance);
                            #[cfg(target_os = "linux")]
                            let pointer_layout = instance.panes.get(&pane_id).map(|p| {
                                (
                                    nest_pane_hit_rect(instance, p, scale_factor),
                                    p.external_wayland_input.as_ref().map(|input| {
                                        let (x, y) = nest_pointer_coords(
                                            instance,
                                            p,
                                            instance.last_mouse_pos,
                                            scale_factor,
                                        );
                                        (input.clone(), x, y)
                                    }),
                                )
                            });
                            if let Some(pane) = instance.panes.get_mut(&pane_id) {
                                    // Unified physical coordinate translation
                                    #[cfg(target_os = "linux")]
                                    let (px, py, pw, ph) = pointer_layout
                                        .as_ref()
                                        .map(|(r, _)| *r)
                                        .unwrap_or_else(|| pane.input_physical_rect(scale_factor));
                                    #[cfg(not(target_os = "linux"))]
                                    let (px, py, pw, ph) = pane.input_physical_rect(scale_factor);
                                    let translated_point: Point2D<f32, DevicePixel> =
                                        Point2D::new(instance.last_mouse_pos.x - px, instance.last_mouse_pos.y - py);

                                    if is_pressed
                                        && button == winit::event::MouseButton::Left
                                        && instance.frameless
                                        && !nest_owns
                                    {
                                        let size = instance.window.inner_size();
                                        let x = instance.last_mouse_pos.x as f64;
                                        let y = instance.last_mouse_pos.y as f64;
                                        let w = size.width as f64;
                                        let h = size.height as f64;
                                        let border = (6.0_f64 * f64::from(scale_factor)).round().max(4.0);

                                        let mut resize_dir = None;
                                        if x < border && y < border {
                                            resize_dir = Some(winit::window::ResizeDirection::NorthWest);
                                        } else if x > w - border && y < border {
                                            resize_dir = Some(winit::window::ResizeDirection::NorthEast);
                                        } else if x < border && y > h - border {
                                            resize_dir = Some(winit::window::ResizeDirection::SouthWest);
                                        } else if x > w - border && y > h - border {
                                            resize_dir = Some(winit::window::ResizeDirection::SouthEast);
                                        } else if x < border {
                                            resize_dir = Some(winit::window::ResizeDirection::West);
                                        } else if x > w - border {
                                            resize_dir = Some(winit::window::ResizeDirection::East);
                                        } else if y < border {
                                            resize_dir = Some(winit::window::ResizeDirection::North);
                                        } else if y > h - border {
                                            resize_dir = Some(winit::window::ResizeDirection::South);
                                        }
                                        
                                        if let Some(dir) = resize_dir {
                                            let translated_point: Point2D<f32, DevicePixel> =
                                                Point2D::new(instance.last_mouse_pos.x - px, instance.last_mouse_pos.y - py);
                                            pane.webview.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                                                MouseButtonAction::Up,
                                                servo_button,
                                                servo::WebViewPoint::Device(translated_point)
                                            )));
                                            instance.is_mouse_down = false;
                                            instance.last_mouse_down_pane_id = None;
                                            let _ = instance.window.drag_resize_window(dir);
                                            return;
                                        }

                                        let mut hit_no_drag = false;
                                        for no_drag_region in &pane.no_drag_regions {
                                            if no_drag_region.contains(translated_point) {
                                                hit_no_drag = true;
                                                break;
                                            }
                                        }

                                        let mut hit_drag = false;
                                        if !hit_no_drag {
                                            for region in &pane.drag_regions {
                                                if region.contains(translated_point) {
                                                    hit_drag = true;
                                                    break;
                                                }
                                            }
                                        }
                                        
                                        if hit_drag {
                                            info!("Rust: Hit Drag Region at {:?} in pane '{}'", translated_point, pane.id);
                                            let translated_point: Point2D<f32, DevicePixel> =
                                                Point2D::new(instance.last_mouse_pos.x - px, instance.last_mouse_pos.y - py);
                                            pane.webview.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                                                MouseButtonAction::Up,
                                                servo_button,
                                                servo::WebViewPoint::Device(translated_point)
                                            )));
                                            instance.is_mouse_down = false;
                                            instance.last_mouse_down_pane_id = None;
                                            let _ = instance.window.drag_window();
                                            return;
                                        } else {
                                            trace!("Rust: Drag check FAILED at {:?} for pane '{}'. Drag regions count: {}. No-drag: {}", 
                                                translated_point, pane.id, pane.drag_regions.len(), pane.no_drag_regions.len());
                                        }
                                    }

                                // Focus on click
                                if is_pressed {
                                    instance.active_pane_id = pane.id.clone();
                                }

                                #[cfg(target_os = "linux")]
                                if let Some((input, x, y)) =
                                    pointer_layout.as_ref().and_then(|(_, ext)| ext.clone())
                                {
                                    input.send_pointer_button_to_pane(
                                        &pane_id,
                                        x,
                                        y,
                                        winit_mouse_button_evdev(button),
                                        is_pressed,
                                    );
                                    return;
                                } else if pane.is_remote {
                                    if let Some(fd) = pane.remote_input_fd {
                                        let surface_id = format!("{}:{}", uuid, pane.id);
                                        let kind = match action {
                                            MouseButtonAction::Down => "MouseDown",
                                            MouseButtonAction::Up => "MouseUp",
                                        };
                                        let btn_num = match servo_button {
                                            ServoMouseButton::Primary => 0,
                                            ServoMouseButton::Auxiliary => 1,
                                            ServoMouseButton::Secondary => 2,
                                            _ => 0,
                                        };
                                        let msg = serde_json::json!({
                                            "type": "Input",
                                            "event": {
                                                "kind": kind,
                                                "surface_id": surface_id,
                                                "generation": 1,
                                                "button": btn_num,
                                                "x": translated_point.x,
                                                "y": translated_point.y,
                                                "modifiers": instance.modifiers.bits(),
                                            }
                                        }).to_string();
                                        forward_remote_input(fd, &msg);
                                    }
                                } else {
                                    pane.webview.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                                        action,
                                        servo_button,
                                        servo::WebViewPoint::Device(translated_point)
                                    )));
                                }
                                #[cfg(not(target_os = "linux"))]
                                {
                                    pane.webview.notify_input_event(InputEvent::MouseButton(
                                        MouseButtonEvent::new(
                                            action,
                                            servo_button,
                                            servo::WebViewPoint::Device(translated_point),
                                        ),
                                    ));
                                }
                            }
                        }
                    },
                    WindowEvent::MouseWheel { delta, .. } => {
                        let scale_factor = instance.window.scale_factor() as f32;
                        // Servo path: ~100 CSS px per wheel notch as device pixels.
                        // Nest path must NOT reuse these — Wayland wheel clients treat
                        // classic axis as ~10 units/detent (then ×120), so feeding
                        // 100×DPR made Discord/Electron jump ~10–20× too far.
                        let line_scroll = 100.0 * scale_factor as f64;
                        let (x, y) = match delta {
                            MouseScrollDelta::LineDelta(lx, ly) => {
                                (lx as f64 * line_scroll, ly as f64 * line_scroll)
                            }
                            MouseScrollDelta::PixelDelta(pos) => (pos.x, pos.y),
                        };
                        let wheel_delta = WheelDelta {
                            x,
                            y,
                            z: 0.0,
                            mode: WheelMode::DeltaPixel,
                        };
                        // Nest: smithay/winit convention — LineDelta → v120 (±120/detent)
                        // + legacy value (±10/detent); PixelDelta → Continuous pixels.
                        #[cfg(target_os = "linux")]
                        let (nest_h, nest_v, nest_v120_h, nest_v120_v, nest_wheel) = match delta {
                            MouseScrollDelta::LineDelta(lx, ly) => {
                                let lx = lx as f64;
                                let ly = ly as f64;
                                (
                                    -lx * 10.0,
                                    -ly * 10.0,
                                    Some((-lx * 120.0).round() as i32),
                                    Some((-ly * 120.0).round() as i32),
                                    true,
                                )
                            }
                            MouseScrollDelta::PixelDelta(pos) => {
                                (-pos.x, -pos.y, None, None, false)
                            }
                        };

                        #[cfg(target_os = "linux")]
                        if instance.game_mode {
                            if let Some(ref game_id) = instance.primary_game_pane {
                                if let Some(pane) = instance.panes.get(game_id) {
                                    if let Some(ref input) = pane.external_wayland_input {
                                        let (mx, my) = nest_pointer_coords(
                                            instance,
                                            pane,
                                            instance.last_mouse_pos,
                                            scale_factor,
                                        );
                                        input.send_pointer_axis_to_pane(
                                            game_id,
                                            mx,
                                            my,
                                            nest_h,
                                            nest_v,
                                            nest_v120_h,
                                            nest_v120_v,
                                            nest_wheel,
                                        );
                                        return;
                                    } else if let Some(ref ws) = pane.external_wayland_server {
                                        let (mx, my) = nest_pointer_coords(
                                            instance,
                                            pane,
                                            instance.last_mouse_pos,
                                            scale_factor,
                                        );
                                        ws.lock().send_pointer_axis_to_pane(
                                            game_id,
                                            mx,
                                            my,
                                            nest_h,
                                            nest_v,
                                            nest_v120_h,
                                            nest_v120_v,
                                            nest_wheel,
                                        );
                                        return;
                                    }
                                }
                            }
                        }

                        #[cfg(target_os = "linux")]
                        if nest_in_overlay_input_mode(instance) {
                            if let Some(target_id) = hit_test_pointer_pane(
                                instance,
                                instance.last_mouse_pos,
                                scale_factor,
                                true,
                            )
                            .map(|p| p.id.clone())
                            {
                                if let Some(pane) = instance.panes.get(&target_id) {
                                    if let Some(ref input) = pane.external_wayland_input {
                                        let (mx, my) = nest_pointer_coords(
                                            instance,
                                            pane,
                                            instance.last_mouse_pos,
                                            scale_factor,
                                        );
                                        input.send_pointer_axis_to_pane(
                                            &target_id,
                                            mx,
                                            my,
                                            nest_h,
                                            nest_v,
                                            nest_v120_h,
                                            nest_v120_v,
                                            nest_wheel,
                                        );
                                        instance.window.request_redraw();
                                        return;
                                    } else if let Some(ref ws) = pane.external_wayland_server {
                                        let (mx, my) = nest_pointer_coords(
                                            instance,
                                            pane,
                                            instance.last_mouse_pos,
                                            scale_factor,
                                        );
                                        ws.lock().send_pointer_axis_to_pane(
                                            &target_id,
                                            mx,
                                            my,
                                            nest_h,
                                            nest_v,
                                            nest_v120_h,
                                            nest_v120_v,
                                            nest_wheel,
                                        );
                                        instance.window.request_redraw();
                                        return;
                                    }
                                }
                            }
                        }

                        if let Some(_) = &instance.active_select {
                            let overlay_pane = instance.panes.get("__lotus_select_overlay");
                            let is_inside_overlay = overlay_pane.map(|p| {
                                if !pane_accepts_pointer_input(p) { return false; }
                                let (px, py, pw, ph) = p.input_physical_rect(scale_factor);
                                let rect = euclid::Rect::new(euclid::Point2D::new(px, py), euclid::Size2D::new(pw, ph));
                                rect.contains(instance.last_mouse_pos)
                            }).unwrap_or(false);

                            if !is_inside_overlay {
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
                                    instance.recalculate_layout(physical_size, scale_factor);
                                    instance.window.request_redraw();
                                }
                                if let Ok(msg) = rmp_serde::encode::to_vec(&serde_json::json!({
                                    "event": "select-element-close",
                                    "window_id": uuid,
                                })) {
                                    if let Some(proxy) = EVENT_LOOP_PROXY.get() {
                                        let _ = proxy.send_event(EngineCommand::IpcMessage(uuid.clone(), msg));
                                    }
                                }
                            }
                        }

                        let wheel_pane = {
                            #[cfg(target_os = "linux")]
                            {
                                hit_test_pointer_pane(
                                    instance,
                                    instance.last_mouse_pos,
                                    scale_factor,
                                    false,
                                )
                                .map(|p| p.id.clone())
                            }
                            #[cfg(not(target_os = "linux"))]
                            {
                                let mut sorted_panes: Vec<_> = instance.panes.values().collect();
                                sorted_panes.sort_by_key(|p| -p.z_index);
                                sorted_panes.into_iter().find_map(|pane| {
                                    if !pane_accepts_pointer_input(pane) {
                                        return None;
                                    }
                                    let (px, py, pw, ph) = pane.input_physical_rect(scale_factor);
                                    let rect = euclid::Rect::new(
                                        euclid::Point2D::new(px, py),
                                        euclid::Size2D::new(pw, ph),
                                    );
                                    if rect.contains(instance.last_mouse_pos) {
                                        Some(pane.id.clone())
                                    } else {
                                        None
                                    }
                                })
                            }
                        };
                        if let Some(pane_id) = wheel_pane {
                            #[cfg(target_os = "linux")]
                            let wheel_layout = instance.panes.get(&pane_id).map(|p| {
                                (
                                    nest_pane_hit_rect(instance, p, scale_factor),
                                    p.external_wayland_input.as_ref().map(|input| {
                                        let (mx, my) = nest_pointer_coords(
                                            instance,
                                            p,
                                            instance.last_mouse_pos,
                                            scale_factor,
                                        );
                                        (input.clone(), mx, my)
                                    }),
                                )
                            });
                            if let Some(pane) = instance.panes.get_mut(&pane_id) {
                                #[cfg(target_os = "linux")]
                                let (px, py, pw, ph) = wheel_layout
                                    .as_ref()
                                    .map(|(r, _)| *r)
                                    .unwrap_or_else(|| pane.input_physical_rect(scale_factor));
                                #[cfg(not(target_os = "linux"))]
                                let (px, py, pw, ph) = pane.input_physical_rect(scale_factor);
                                let mut translated_point: Point2D<f32, DevicePixel> =
                                    Point2D::new(instance.last_mouse_pos.x - px, instance.last_mouse_pos.y - py);
                                #[cfg(target_os = "linux")]
                                if let Some((input, mx, my)) =
                                    wheel_layout.as_ref().and_then(|(_, ext)| ext.clone())
                                {
                                    input.send_pointer_axis_to_pane(
                                        &pane_id,
                                        mx,
                                        my,
                                        nest_h,
                                        nest_v,
                                        nest_v120_h,
                                        nest_v120_v,
                                        nest_wheel,
                                    );
                                    instance.window.request_redraw();
                                } else if pane.is_remote {
                                    if let Some(fd) = pane.remote_input_fd {
                                        let surface_id = format!("{}:{}", uuid, pane.id);
                                        let msg = serde_json::json!({
                                            "type": "Input",
                                            "event": {
                                                "kind": "MouseWheel",
                                                "surface_id": surface_id,
                                                "generation": 1,
                                                "x": translated_point.x,
                                                "y": translated_point.y,
                                                "dx": x,
                                                "dy": y,
                                                "modifiers": instance.modifiers.bits(),
                                            }
                                        }).to_string();
                                        forward_remote_input(fd, &msg);
                                    }
                                } else {
                                    pane.webview.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                                        wheel_delta,
                                        servo::WebViewPoint::Device(translated_point)
                                    )));
                                    pane.needs_repaint = true;
                                    pane.needs_repaint_since.get_or_insert_with(std::time::Instant::now);
                                }
                                #[cfg(not(target_os = "linux"))]
                                {
                                    let _ = (pw, ph);
                                    pane.webview.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                                        wheel_delta,
                                        servo::WebViewPoint::Device(translated_point),
                                    )));
                                    pane.needs_repaint = true;
                                    pane.needs_repaint_since.get_or_insert_with(std::time::Instant::now);
                                }
                                instance.window.request_redraw();
                            }
                        }
                    },
                    WindowEvent::Touch(touch) => {
                        #[cfg(target_os = "linux")]
                        if nest_in_overlay_input_mode(instance)
                            && !instance.os_focused
                            && is_gamescope_session()
                        {
                            instance.os_focused = true;
                            nest_sync_evdev_touch_capture(instance);
                        }
                        let scale_factor = instance.window.scale_factor() as f32;
                        let point = Point2D::new(touch.location.x as f32, touch.location.y as f32);
                        #[cfg(target_os = "linux")]
                        let time_ms = (crate::pacing::clock_monotonic_ns() / 1_000_000) as u32;
                        #[cfg(not(target_os = "linux"))]
                        let time_ms = 0u32;
                        let needs_wl_frame = dispatch_touch_point(
                            instance,
                            &self.callback,
                            &uuid,
                            touch.id,
                            touch.phase,
                            point,
                            time_ms,
                            scale_factor,
                            true,
                        );
                        #[cfg(target_os = "linux")]
                        if needs_wl_frame {
                            nest_flush_touch_frame(instance);
                        }
                        #[cfg(not(target_os = "linux"))]
                        let _ = needs_wl_frame;
                    },
                    WindowEvent::Moved(position) => {
                        let mut msg = Vec::new();
                        if rmp_serde::encode::write(&mut msg, &serde_json::json!({
                            "event": "moved",
                            "window_id": uuid,
                            "x": position.x,
                            "y": position.y
                        })).is_ok() {
                            let mut wrapped = Vec::with_capacity(msg.len() + 1);
                            wrapped.push(MSG_TYPE_DATA);
                            wrapped.extend(msg);
                            self.callback.call((uuid.clone(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                        }
                    },
                    WindowEvent::Occluded(occluded) => {
                        if let Some(instance) = self.windows.get_mut(&uuid) {
                            instance.os_occluded = occluded;
                            sync_minimized_from_os(instance);
                            apply_refresh_policy(instance);
                            // Under gamescope, Occluded is unreliable — keep painting.
                            #[cfg(target_os = "linux")]
                            let keep_painting = is_gamescope_session() || !occluded;
                            #[cfg(not(target_os = "linux"))]
                            let keep_painting = !occluded;
                            if keep_painting {
                                instance.window.request_redraw();
                            }
                        }
                    },
                    WindowEvent::Focused(focused) => {
                        if let Some(instance) = self.windows.get_mut(&uuid) {
                            instance.os_focused = focused;
                            #[cfg(target_os = "linux")]
                            {
                                nest_sync_evdev_mouse_capture(instance);
                                nest_sync_evdev_touch_capture(instance);
                            }
                            sync_minimized_from_os(instance);
                            apply_refresh_policy(instance);
                            if !focused {
                                // Keep current dragged geometry; drop capture so a missed
                                // mouse-up cannot leave the seam or nested button stuck.
                                instance.cancel_gutter_drag_keep();
                                nest_cancel_active_touches(instance, &uuid);
                                #[cfg(target_os = "linux")]
                                nest_release_all_external_buttons(
                                    instance,
                                    instance.window.scale_factor() as f32,
                                );
                                #[cfg(target_os = "linux")]
                                nest_release_all_external_keys(instance);
                            }
                            // Kick a redraw so focused remotes resume at full rate immediately.
                            // Gamescope often never delivers Focused(true) to X11 clients.
                            #[cfg(target_os = "linux")]
                            let keep_painting = is_gamescope_session() || focused;
                            #[cfg(not(target_os = "linux"))]
                            let keep_painting = focused;
                            if keep_painting {
                                instance.window.request_redraw();
                            }
                        }
                        let event_name = if focused { "focused" } else { "unfocused" };
                        let mut msg = Vec::new();
                        if rmp_serde::encode::write(&mut msg, &serde_json::json!({
                            "event": event_name,
                            "window_id": uuid
                        })).is_ok() {
                            let mut wrapped = Vec::with_capacity(msg.len() + 1);
                            wrapped.push(MSG_TYPE_DATA);
                            wrapped.extend(msg);
                            self.callback.call((uuid.clone(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                        }
                    },
                    WindowEvent::HoveredFile(path) => {
                        let path_str = path.to_string_lossy().into_owned();
                        // Notify Node.js
                        let mut msg = Vec::new();
                        if rmp_serde::encode::write(&mut msg, &serde_json::json!({
                            "event": "file-hover", "window_id": uuid, "path": path_str
                        })).is_ok() {
                            let mut wrapped = Vec::with_capacity(msg.len() + 1);
                            wrapped.push(MSG_TYPE_DATA);
                            wrapped.extend(msg);
                            self.callback.call((uuid.clone(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                        }
                        // Push to renderer — standard [[channel, payload]] msgpack batch.
                        // to_vec_named is used intentionally (same as to_vec but with
                        // named struct fields) to produce human-readable msgpack maps;
                        // consistent with the serde_json::Value payloads used here.
                        if let Some(senders) = WS_SENDERS.get() {
                            if let Ok(packed) = rmp_serde::encode::to_vec_named(
                                &vec![("file-hover", serde_json::json!({ "path": path_str }))]
                            ) {
                                let msg = axum::extract::ws::Message::Binary(packed.into());
                                for entry in senders.iter() {
                                    if entry.key().starts_with(&format!("{}:", uuid)) || entry.key() == &uuid {
                                        let _ = entry.value().send(msg.clone());
                                    }
                                }
                            }
                        }
                    },
                    WindowEvent::HoveredFileCancelled => {
                        let mut msg = Vec::new();
                        if rmp_serde::encode::write(&mut msg, &serde_json::json!({
                            "event": "file-hover-cancelled", "window_id": uuid
                        })).is_ok() {
                            let mut wrapped = Vec::with_capacity(msg.len() + 1);
                            wrapped.push(MSG_TYPE_DATA);
                            wrapped.extend(msg);
                            self.callback.call((uuid.clone(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                        }
                        if let Some(senders) = WS_SENDERS.get() {
                            if let Ok(packed) = rmp_serde::encode::to_vec_named(
                                &vec![("file-hover-cancelled", serde_json::json!(null))]
                            ) {
                                let msg = axum::extract::ws::Message::Binary(packed.into());
                                for entry in senders.iter() {
                                    if entry.key().starts_with(&format!("{}:", uuid)) || entry.key() == &uuid {
                                        let _ = entry.value().send(msg.clone());
                                    }
                                }
                            }
                        }
                    },
                    WindowEvent::DroppedFile(path) => {
                        let path_str = path.to_string_lossy().into_owned();
                        // Notify Node.js
                        let mut msg = Vec::new();
                        if rmp_serde::encode::write(&mut msg, &serde_json::json!({
                            "event": "file-drop", "window_id": uuid, "path": path_str
                        })).is_ok() {
                            let mut wrapped = Vec::with_capacity(msg.len() + 1);
                            wrapped.push(MSG_TYPE_DATA);
                            wrapped.extend(msg);
                            self.callback.call((uuid.clone(), vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking);
                        }
                        // Push to renderer
                        if let Some(senders) = WS_SENDERS.get() {
                            if let Ok(packed) = rmp_serde::encode::to_vec_named(
                                &vec![("file-drop", serde_json::json!({ "path": path_str }))]
                            ) {
                                let msg = axum::extract::ws::Message::Binary(packed.into());
                                for entry in senders.iter() {
                                    if entry.key().starts_with(&format!("{}:", uuid)) || entry.key() == &uuid {
                                        let _ = entry.value().send(msg.clone());
                                    }
                                }
                            }
                        }
                    },
                    WindowEvent::ModifiersChanged(modifiers) => {
                        instance.modifiers = map_winit_modifiers(modifiers);
                    },
                    WindowEvent::CursorLeft { .. } => {
                        // Without a button: drop gutter capture (keep geometry) and hover.
                        if !instance.is_mouse_down {
                            instance.cancel_gutter_drag_keep();
                            clear_gutter_hover_state(instance);
                            instance.hover_pane_id = None;
                            #[cfg(target_os = "linux")]
                            nest_clear_nested_cursor(instance);
                            instance.window.set_cursor(winit::window::CursorIcon::Default);
                        }
                    },
                    WindowEvent::Ime(ime) => {
                        #[cfg(target_os = "linux")]
                        if nest_in_overlay_input_mode(instance) {
                            match ime {
                                // Enter registers the text-input object after the
                                // first enable, so the cursor rect has to be sent again.
                                winit::event::Ime::Enabled => {
                                    nest_set_overlay_text_input(instance, true);
                                }
                                winit::event::Ime::Commit(text) => {
                                    nest_forward_overlay_text(instance, &text);
                                }
                                _ => {}
                            }
                        }
                    }
                    WindowEvent::KeyboardInput {
                        event,
                        is_synthetic,
                        ..
                    } => {
                        // Escape during gutter drag: revert to start snapshot.
                        if event.state == winit::event::ElementState::Pressed
                            && instance.active_gutter_drag.is_some()
                        {
                            let is_escape = matches!(
                                event.logical_key,
                                winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape)
                            );
                            if is_escape {
                                let scale_factor = instance.window.scale_factor() as f32;
                                if instance.cancel_gutter_drag_revert(scale_factor) {
                                    let physical_size = instance.window.inner_size();
                                    instance.recalculate_layout(physical_size, scale_factor);
                                    instance.window.request_redraw();
                                }
                                instance.window.set_cursor(winit::window::CursorIcon::Default);
                                return;
                            }
                        }

                        // Focus-sync synthetics (winit) must not reach clients — they
                        // re-press already-held keys and look like duplicates.
                        if is_synthetic {
                            return;
                        }

                        #[cfg(target_os = "linux")]
                        {
                            // EC1: Released for keys whose Pressed was host-consumed — never forward.
                            if event.state == winit::event::ElementState::Released
                                && instance.host_hotkey_pressed.remove(&event.physical_key)
                            {
                                return;
                            }

                            // EC3: any window with a non-empty host hotkey table.
                            // Match PhysicalKey::Code + Ctrl|Alt|Shift|Super (ignore lock keys).
                            if !instance.host_hotkeys.is_empty()
                                && event.state == winit::event::ElementState::Pressed
                                && !event.repeat
                            {
                                if let winit::keyboard::PhysicalKey::Code(code) = event.physical_key
                                {
                                    let pressed_mods =
                                        crate::window::host_hotkey_mod_mask(instance.modifiers);
                                    let matched_id = instance
                                        .host_hotkeys
                                        .values()
                                        .find(|b| {
                                            b.key == code && b.modifiers == pressed_mods
                                        })
                                        .map(|b| b.id.clone());
                                    if let Some(id) = matched_id {
                                        // Game input: only the mode toggle may steal
                                        // keys from the nest. Overlay binds (Discord,
                                        // HUD, …) must fall through so F9/F10 reach
                                        // the game. Atrium only registers toggle-mode
                                        // while game_mode; this is the safety net.
                                        if instance.game_mode
                                            && id != "toggle-mode"
                                            && !id.starts_with("screenshot-snip:")
                                        {
                                            // unmatched — forward below
                                        } else {
                                            instance.host_hotkey_pressed.insert(event.physical_key);
                                            push_host_ipc(
                                                &self.callback,
                                                &uuid,
                                                "nest-hotkey",
                                                serde_json::json!({ "id": id }),
                                            );
                                            return;
                                        }
                                    }
                                }
                            }
                        }

                        #[cfg(target_os = "linux")]
                        if instance.game_mode {
                            // Auto-heal focus flag if Gamescope delivers game keys without Focused(true).
                            if !instance.os_focused && is_gamescope_session() {
                                instance.os_focused = true;
                                nest_sync_evdev_mouse_capture(instance);
                            }
                            // Wayland clients repeat locally via wl_keyboard.repeat_info.
                            // Forwarding winit repeats → duplicated characters.
                            if event.repeat {
                                return;
                            }
                            if let Some(ref game_id) = instance.primary_game_pane {
                                if let Some(pane) = instance.panes.get(game_id) {
                                    if let Some(ref input) = pane.external_wayland_input {
                                        use winit::platform::scancode::PhysicalKeyExtScancode;
                                        if let Some(scancode) = event.physical_key.to_scancode() {
                                            let is_pressed =
                                                event.state == winit::event::ElementState::Pressed;
                                            let kc = scancode + 8;
                                            let gid = game_id.clone();
                                            let inp = input.clone();
                                            inp.send_keyboard_to_pane(&gid, kc, is_pressed);
                                            track_external_key(instance, &gid, kc, is_pressed);
                                        }
                                        return;
                                    } else if let Some(ref ws) = pane.external_wayland_server {
                                        use winit::platform::scancode::PhysicalKeyExtScancode;
                                        if let Some(scancode) = event.physical_key.to_scancode() {
                                            let is_pressed = event.state == winit::event::ElementState::Pressed;
                                            let kc = scancode + 8;
                                            let gid = game_id.clone();
                                            ws.lock().send_keyboard_to_pane(&gid, kc, is_pressed);
                                            track_external_key(instance, &gid, kc, is_pressed);
                                        }
                                        return;
                                    }
                                }
                            }
                        }

                        let state = match event.state {
                            winit::event::ElementState::Pressed => KeyState::Down,
                            winit::event::ElementState::Released => KeyState::Up,
                        };
                        
                        let key = map_winit_key(&event.logical_key);
                        let code = map_winit_code(event.physical_key);
                        
                        let keyboard_event = ServoKeyboardEvent::new_without_event(
                            state,
                            key,
                            code,
                            Location::Standard,
                            instance.modifiers,
                            event.repeat,
                            false, // is_composing
                        );
                        
                        // Overlay / normal lotus: sticky click focus only. Never follow
                        // hover onto the game (that was sending keys into the game whenever
                        // the cursor left Discord onto the wallpaper).
                        #[cfg(target_os = "linux")]
                        if nest_in_overlay_input_mode(instance) {
                            nest_note_input_device(
                                instance,
                                &self.callback,
                                &uuid,
                                "keyboard",
                            );
                        }
                        #[cfg(target_os = "linux")]
                        let keyboard_pane_id = {
                            let id = instance.active_pane_id.clone();
                            if id.is_empty()
                                || (nest_in_overlay_input_mode(instance)
                                    && nest_is_primary_game(instance, &id))
                            {
                                None
                            } else {
                                Some(id)
                            }
                        };
                        #[cfg(not(target_os = "linux"))]
                        let keyboard_pane_id = Some(instance.active_pane_id.clone());

                        #[cfg(target_os = "linux")]
                        if event.state == winit::event::ElementState::Released {
                            use winit::platform::scancode::PhysicalKeyExtScancode;
                            if let Some(scancode) = event.physical_key.to_scancode() {
                                let kc = scancode + 8;
                                let stale_panes: Vec<String> = instance
                                    .pressed_external_keys
                                    .iter()
                                    .filter(|(pid, k)| {
                                        *k == kc
                                            && keyboard_pane_id.as_deref() != Some(pid.as_str())
                                    })
                                    .map(|(pid, _)| pid.clone())
                                    .collect();
                                for pid in stale_panes {
                                    if let Some(pane) = instance.panes.get(&pid) {
                                        if let Some(ref input) = pane.external_wayland_input {
                                            input.send_keyboard_to_pane(&pid, kc, false);
                                        } else if let Some(ref ws) = pane.external_wayland_server {
                                            ws.lock().send_keyboard_to_pane(&pid, kc, false);
                                        }
                                    }
                                    track_external_key(instance, &pid, kc, false);
                                }
                            }
                        }

                        if let Some(ref keyboard_pane_id) = keyboard_pane_id {
                            if let Some(pane) = instance.panes.get(keyboard_pane_id) {
                                #[cfg(target_os = "linux")]
                                if let Some(ref input) = pane.external_wayland_input {
                                    // Same as game mode: client-side repeat only.
                                    if event.repeat {
                                        return;
                                    }
                                    use winit::platform::scancode::PhysicalKeyExtScancode;
                                    if let Some(scancode) = event.physical_key.to_scancode() {
                                        let is_pressed =
                                            event.state == winit::event::ElementState::Pressed;
                                        let kc = scancode + 8;
                                        let pid = pane.id.clone();
                                        let inp = input.clone();
                                        inp.send_keyboard_to_pane(&pid, kc, is_pressed);
                                        track_external_key(instance, &pid, kc, is_pressed);
                                    }
                                    return;
                                } else if let Some(ref ws) = pane.external_wayland_server {
                                    // Same as game mode: client-side repeat only.
                                    if event.repeat {
                                        return;
                                    }
                                    use winit::platform::scancode::PhysicalKeyExtScancode;
                                    if let Some(scancode) = event.physical_key.to_scancode() {
                                        let is_pressed =
                                            event.state == winit::event::ElementState::Pressed;
                                        let kc = scancode + 8;
                                        let pid = pane.id.clone();
                                        ws.lock().send_keyboard_to_pane(&pid, kc, is_pressed);
                                        track_external_key(instance, &pid, kc, is_pressed);
                                    }
                                    return;
                                }
                                if pane.is_remote {
                                    if let Some(fd) = pane.remote_input_fd {
                                        let surface_id = format!("{}:{}", uuid, pane.id);
                                        let kind = match event.state {
                                            winit::event::ElementState::Pressed => "KeyDown",
                                            winit::event::ElementState::Released => "KeyUp",
                                        };
                                        let key_str = map_winit_logical_key(&event.logical_key);
                                        let code_str = map_winit_physical_key(event.physical_key);
                                        let repeat = event.repeat;
                                        let msg = serde_json::json!({
                                            "type": "Input",
                                            "event": {
                                                "kind": kind,
                                                "surface_id": surface_id,
                                                "generation": 1,
                                                "key": key_str,
                                                "code": code_str,
                                                "keycode": 0,
                                                "modifiers": instance.modifiers.bits(),
                                                "repeat": repeat,
                                            }
                                        })
                                        .to_string();
                                        forward_remote_input(fd, &msg);
                                    }
                                } else {
                                    pane.webview
                                        .notify_input_event(InputEvent::Keyboard(keyboard_event));
                                }
                            }
                        }
                    },
                    _ => {}
                }
            }
        }

        if let Some(servo) = &self.servo {
            servo.spin_event_loop();
        }
    }
}
