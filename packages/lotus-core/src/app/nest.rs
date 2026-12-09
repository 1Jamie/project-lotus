//! Nested Wayland / Gamescope / input / display helpers for LotusApp.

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

pub(super) fn map_winit_logical_key(k: &winit::keyboard::Key) -> String {
    match k {
        winit::keyboard::Key::Named(named) => format!("{:?}", named),
        winit::keyboard::Key::Character(s) => s.as_str().to_string(),
        _ => "Unidentified".to_string(),
    }
}

pub(super) fn map_winit_physical_key(k: winit::keyboard::PhysicalKey) -> String {
    match k {
        winit::keyboard::PhysicalKey::Code(code) => format!("{:?}", code),
        _ => "Unidentified".to_string(),
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn forward_remote_input(fd: std::os::unix::io::RawFd, json: &str) {
    let mut bytes = json.as_bytes().to_vec();
    bytes.push(b'\n');
    unsafe {
        let _ = libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len());
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn forward_remote_input(_fd: i32, _json: &str) {}

/// Push a Track-1 IPC batch to renderer WebSockets. Renderer `_processRaw` requires the
/// leading `MSG_TYPE_DATA` (0x02) byte — bare msgpack is silently dropped.
pub(super) fn push_renderer_ipc(window_id: &str, channel: &str, payload: serde_json::Value) {
    let Some(senders) = WS_SENDERS.get() else {
        return;
    };
    let Ok(packed) = rmp_serde::encode::to_vec_named(&vec![(channel, payload)]) else {
        return;
    };
    let mut wrapped = Vec::with_capacity(packed.len() + 1);
    wrapped.push(MSG_TYPE_DATA);
    wrapped.extend(packed);
    let msg = axum::extract::ws::Message::Binary(wrapped.into());
    for entry in senders.iter() {
        if entry.key().starts_with(&format!("{}:", window_id)) || entry.key() == window_id {
            let _ = entry.value().send(msg.clone());
        }
    }
}

/// Push a Track-1 IPC batch straight to the Node host callback (no Servo WS hop).
/// Use for latency-sensitive atrium input (pad Nav / Tab / ToggleOverlay / hotkeys).
pub(super) fn push_host_ipc(
    callback: &ThreadsafeFunction<(String, Vec<napi::bindgen_prelude::Buffer>), ErrorStrategy::Fatal>,
    window_id: &str,
    channel: &str,
    payload: serde_json::Value,
) {
    push_host_ipc_mode(
        callback,
        window_id,
        channel,
        payload,
        ThreadsafeFunctionCallMode::NonBlocking,
    );
}

pub(super) fn push_host_ipc_mode(
    callback: &ThreadsafeFunction<(String, Vec<napi::bindgen_prelude::Buffer>), ErrorStrategy::Fatal>,
    window_id: &str,
    channel: &str,
    payload: serde_json::Value,
    mode: ThreadsafeFunctionCallMode,
) {
    let Ok(packed) = rmp_serde::encode::to_vec_named(&vec![(channel, payload)]) else {
        return;
    };
    let mut wrapped = Vec::with_capacity(packed.len() + 1);
    wrapped.push(MSG_TYPE_DATA);
    wrapped.extend(packed);
    // NonBlocking can drop under Node load (looks like controller-only lag spikes);
    // Blocking keeps pad Tab/ToggleOverlay ordered with the UI thread.
    let _ = callback.call((window_id.to_string(), vec![wrapped.into()]), mode);
}

#[cfg(target_os = "linux")]
/// Linux `BTN_*` codes for nested wl_pointer / Xwayland.
///
/// winit collapses BTN_SIDE|BTN_BACK → `Back` and BTN_EXTRA|BTN_FORWARD → `Forward`.
/// Games expect mouse4/mouse5 as SIDE/EXTRA (0x113/0x114). Mapping Back→FORWARD and
/// Forward→BACK (the old values) dropped Corsair side-button melee binds.
pub(super) fn winit_mouse_button_evdev(button: winit::event::MouseButton) -> u32 {
    const BTN_LEFT: u32 = 0x110;
    const BTN_RIGHT: u32 = 0x111;
    const BTN_MIDDLE: u32 = 0x112;
    const BTN_SIDE: u32 = 0x113;
    const BTN_EXTRA: u32 = 0x114;
    match button {
        winit::event::MouseButton::Left => BTN_LEFT,
        winit::event::MouseButton::Right => BTN_RIGHT,
        winit::event::MouseButton::Middle => BTN_MIDDLE,
        winit::event::MouseButton::Back => BTN_SIDE,
        winit::event::MouseButton::Forward => BTN_EXTRA,
        // Wayland `Other` is already an evdev code; X11 `Other` is a button number.
        winit::event::MouseButton::Other(v) if (v as u32) >= BTN_LEFT => v as u32,
        winit::event::MouseButton::Other(8) => BTN_SIDE,
        winit::event::MouseButton::Other(9) => BTN_EXTRA,
        winit::event::MouseButton::Other(v) => BTN_LEFT.saturating_add(v.saturating_sub(1) as u32),
    }
}

/// Kill nested Proton/Discord children, then tear down the nested compositor.
#[cfg(target_os = "linux")]
pub(super) fn nest_teardown_window(instance: &mut WindowInstance) {
    let _ = instance.rendering_context.make_current();
    instance.game_activity_probe.destroy(&instance.gl);
    crate::evdev_mouse::set_capture_active(false);
    crate::evdev_mouse::set_target(None);
    crate::evdev_touch::set_active(false);
    // Children first while the nested display is still alive.
    for pane in instance.panes.values_mut() {
        let pid = pane.external_child_pid.take().unwrap_or(0);
        let tag = pane.external_session_tag.take();
        if pid > 0 || tag.is_some() {
            crate::window::terminate_external_child(pid, tag.as_deref());
        }
        if let (Some(ref ws), Some(ref slot_arc)) = (&instance.nested_compositor, &pane.external_surface_slot) {
            let mut slot = slot_arc.lock();
            ws.lock().queue_slot_gl_cleanup(&mut slot, None);
        }
        pane.external_wayland_input = None;
        pane.external_wayland_server = None;
        pane.external_surface_slot = None;
    }
    instance.wayland_input = None;
    if let Some(ws) = instance.nested_compositor.take() {
        let ws_guard = ws.lock();
        let mut main_slot = ws_guard.slot.lock();
        ws_guard.queue_slot_gl_cleanup(&mut main_slot, None);
        drop(main_slot);
        ws_guard.drain_pending_gl_cleanup(&instance.gl);
        drop(ws_guard);
        drop(ws);
        info!("[lotus-nest] nested compositor dropped");
    }
}

pub(super) fn nest_set_pane_visible(instance: &mut WindowInstance, pane_id: &str, visible: bool) {
    instance.layout_root.set_leaf_visible(pane_id, visible);
    #[cfg(target_os = "linux")]
    crate::dbus_notify::set_source_pane_visible(pane_id, visible);
    if !visible {
        crate::gl::compositor::destroy_local_ghost(instance, pane_id);
    }
    if let Some(pane) = instance.panes.get_mut(pane_id) {
        pane.pending_visible = visible;
        pane.is_dirty = true;
        pane.frame_seq = pane.frame_seq.wrapping_add(1);

        // Keep Servo painting while the host just stops compositing this pane.
        // webview.hide()/show() throttles the document and clears rAF; unthrottle
        // does not re-schedule callbacks, so reveal stayed blank until a resize
        // forced a Webrender frame. Overlay toggles need the paint loop left alone.
        //
        // Also exit compositor freeze: visibility dirty used to set is_resizing
        // without a size change, which locked LocalFreeze on a ghost forever.
        pane.ghost_valid = false;
        pane.is_resizing = false;

        #[cfg(target_os = "linux")]
        if pane.external_wayland_server.is_some() {
            // Nested panes have no Servo resize transaction — commit visibility now so
            // composite + hit-testing match pending_visible without a window resize.
            // Client buffer size stays fixed (game output / overlay client size);
            // dock geometry is composite-only (cover/contain scale).
            pane.is_visible = visible;
        }
    }
    if let Some(active) = instance.active_layout.panes.get_mut(pane_id) {
        active.visible = visible;
    }
    if let Some(staged) = instance.staged_layout.panes.get_mut(pane_id) {
        staged.visible = visible;
    }
    #[cfg(target_os = "linux")]
    if let Some(ref ws) = instance.nested_compositor {
        ws.lock().send_pane_visible(pane_id, visible);
    }
    #[cfg(target_os = "linux")]
    nest_sync_evdev_touch_capture(instance);
    instance.force_scene_repaint = true;
    instance.window.request_redraw();
}

/// Paint one Servo pane into its offscreen FBO if `needs_repaint` is set.
/// Returns `true` when a new frame was painted.
pub(super) unsafe fn paint_servo_pane(p: &mut PaneInstance, gl: &glow::Context) -> bool {
    if !p.needs_repaint {
        return false;
    }
    if let Some(target_size) = p.ready_frame_size {
        let safe_size = ServoPhysicalSize::new(target_size.width.max(1), target_size.height.max(1));
        // Stale frame: a newer webview.resize() already moved Webrender/FB past
        // this ready size. Painting it asserts in webrender or leaves inside_frame.
        if p.requested_servo_size != safe_size {
            p.needs_repaint = false;
            p.needs_repaint_since = None;
            p.ready_to_repaint.store(true, Ordering::SeqCst);
            return false;
        }
        if p.offscreen_ctx.size() != safe_size {
            let _ = p.offscreen_ctx.make_current();
            p.offscreen_ctx.resize(safe_size);
        }
    }

    let mut painted = false;
    let current_size = p.offscreen_ctx.size();
    if current_size.width > 0 && current_size.height > 0 {
        if let Some(target_size) = p.ready_frame_size {
            let safe_size = ServoPhysicalSize::new(target_size.width.max(1), target_size.height.max(1));
            if current_size != safe_size {
                p.needs_repaint = false;
                p.needs_repaint_since = None;
                p.ready_to_repaint.store(true, Ordering::SeqCst);
                return false;
            }
        }
        let _ = p.offscreen_ctx.make_current();
        use glow::HasContext;
        // Shared window GL (SHM / compositor). Reset unpack so Webrender
        // Immediate uploads see default pixel-store state.
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
        gl.bind_buffer(glow::PIXEL_UNPACK_BUFFER, None);
        while gl.get_error() != glow::NO_ERROR {}
        // Webrender asserts are process-fatal; isolate one bad frame so a
        // resize race cannot take down the host.
        let paint_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            p.webview.paint();
        }));
        if let Err(payload) = paint_result {
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".into());
            warn!(
                "Rust: webview.paint panicked for pane '{}' (size {}x{}): {msg}",
                p.id, current_size.width, current_size.height
            );
        } else {
            p.first_frame_painted = true;
            p.frame_seq = p.frame_seq.wrapping_add(1);
            painted = true;
        }
    }
    p.needs_repaint = false;
    p.needs_repaint_since = None;
    // Re-arm after paint so Servo can notify the next frame
    // (NewFrameReady no longer re-arms — avoids user-event livelock).
    p.ready_to_repaint.store(true, Ordering::SeqCst);
    painted
}

/// Physical rect for overlay resize grips: staged layout + external contain-fit.
///
/// No CSD shadow inset — Ptyxis launches `--fullscreen` (flush content edge). The
/// old ~12 CSS-px inset stacked on top of that and pushed left/bottom grips into
/// the terminal. Drag math already uses `pane.rect`; hit-test must match the same
/// visible edge.
pub(super) fn overlay_resize_pane_rect(
    instance: &WindowInstance,
    pane: &PaneInstance,
    scale_factor: f32,
) -> (f32, f32, f32, f32) {
    let (px, py, pw, ph) = nest_pane_hit_rect(instance, pane, scale_factor);
    #[cfg(target_os = "linux")]
    if let Some(ref slot) = pane.external_surface_slot {
        let guard = slot.lock();
        if guard.width > 0 && guard.height > 0 {
            let (_, _, cw, ch) = guard.effective_content_rect();
            return crate::overlay_resize::contain_fit_content_rect(
                px,
                py,
                pw,
                ph,
                cw,
                ch,
            );
        }
    }
    let _ = scale_factor;
    (px, py, pw, ph)
}

/// Physical rect for pointer hit-testing; matches staged compositor placement in atrium.
pub(super) fn nest_pane_hit_rect(
    instance: &WindowInstance,
    pane: &PaneInstance,
    scale_factor: f32,
) -> (f32, f32, f32, f32) {
    #[cfg(target_os = "linux")]
    if instance.nested_compositor.is_some() {
        if let Some(staged) = instance.staged_layout.panes.get(&pane.id) {
            if staged.rect.size.width > 0 && staged.rect.size.height > 0 {
                let r = staged.rect;
                return (
                    r.origin.x as f32,
                    r.origin.y as f32,
                    r.size.width as f32,
                    r.size.height as f32,
                );
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = instance;
    pane.input_physical_rect(scale_factor)
}

/// Host overlay edge resize: cursor feedback + drag reflow (no visible chrome).
pub(super) fn overlay_resize_handle_cursor(
    instance: &mut WindowInstance,
    point: Point2D<f32, servo::DevicePixel>,
    scale_factor: f32,
) -> bool {
    use crate::overlay_resize::{
        compute_resized_rect, cursor_for_edge, hit_test_overlay_resize,
    };

    if let Some(ref drag) = instance.active_overlay_resize.clone() {
        let Some(pane) = instance.panes.get(&drag.pane_id) else {
            instance.active_overlay_resize = None;
            return true;
        };
        let Some(policy) = pane.overlay_resize.clone() else {
            instance.active_overlay_resize = None;
            return true;
        };
        let window = instance.window.inner_size();
        let window_w = window.width as f32 / scale_factor;
        let window_h = window.height as f32 / scale_factor;
        let cursor_x = point.x / scale_factor;
        let cursor_y = point.y / scale_factor;
        let next = compute_resized_rect(&policy, drag, cursor_x, cursor_y, window_w, window_h);
        let edge = drag.edge;
        let pane_id = drag.pane_id.clone();
        instance.apply_floating_pane_rect(&pane_id, next, scale_factor);
        // Host owns the cursor for the drag — don't let a stale nested flag block restore.
        #[cfg(target_os = "linux")]
        {
            instance.nested_cursor_applied = false;
        }
        instance.window.set_cursor(cursor_for_edge(edge));
        return true;
    }

    if !instance.is_mouse_down {
        if let Some((pid, edge)) = hit_test_overlay_resize(
            instance.panes.values(),
            point,
            scale_factor,
            pane_accepts_pointer_input,
            |p| overlay_resize_pane_rect(instance, p, scale_factor),
        ) {
            let entering = instance.overlay_resize_hover.as_ref().map(|(p, e)| (p.as_str(), *e))
                != Some((pid.as_str(), edge));
            instance.overlay_resize_hover = Some((pid.clone(), edge));
            // Host ColResize/RowResize must beat any nested client arrow.
            #[cfg(target_os = "linux")]
            {
                instance.nested_cursor_applied = false;
                if entering {
                    // Same flash class as overlay-open: wallpaper reseat leaves the
                    // nest seat on primary, so the game soft-cursor keeps painting
                    // inside the upscaled Fill (full-host tall) while we wear the
                    // grip shoe. Clear primary, then seat the overlay pane under
                    // the grip so leave→content never re-enters the game for a frame.
                    if let Some(ref ws) = instance.nested_compositor {
                        ws.lock().clear_pointer_focus();
                    }
                    if let Some(pane) = instance.panes.get(&pid) {
                        if let Some(ref ws) = pane.external_wayland_server.clone() {
                            let (tx, ty) =
                                nest_pointer_coords(instance, pane, point, scale_factor);
                            ws.lock().send_pointer_motion_to_pane(&pid, tx, ty);
                            instance.hover_pane_id = Some(pid.clone());
                            instance.last_overlay_pointer = Some((pid.clone(), tx, ty));
                        }
                    }
                }
            }
            instance.window.set_cursor(cursor_for_edge(edge));
            return true;
        }
        if instance.overlay_resize_hover.take().is_some() {
            // Leave grip → same shoe swap as nest_apply_game_mode(overlay).
            #[cfg(target_os = "linux")]
            {
                nest_clear_nested_cursor(instance);
                instance.nested_cursor = None;
                instance.nested_cursor_applied = false;
            }
            instance.window.set_cursor_visible(true);
            instance.window.set_cursor(winit::window::CursorIcon::Default);
        }
    }
    false
}

pub(super) fn overlay_resize_handle_button(
    instance: &mut WindowInstance,
    point: Point2D<f32, servo::DevicePixel>,
    scale_factor: f32,
    is_pressed: bool,
    button: winit::event::MouseButton,
) -> bool {
    use crate::overlay_resize::{hit_test_overlay_resize, ActiveOverlayResizeDrag};

    if button != winit::event::MouseButton::Left {
        return false;
    }
    if !is_pressed {
        if instance.active_overlay_resize.take().is_some() {
            return true;
        }
        return false;
    }
    let Some((pid, edge)) = hit_test_overlay_resize(
        instance.panes.values(),
        point,
        scale_factor,
        pane_accepts_pointer_input,
        |p| overlay_resize_pane_rect(instance, p, scale_factor),
    ) else {
        return false;
    };
    let Some(start_rect) = instance.panes.get(&pid).map(|p| p.rect) else {
        return false;
    };
    instance.active_overlay_resize = Some(ActiveOverlayResizeDrag {
        pane_id: pid,
        edge,
        start_rect,
    });
    instance.last_mouse_down_pane_id = None;
    true
}

/// Topmost pane under the cursor (z-order), same as standard lotus overlay routing.
///
/// When `exclude_primary_game` is set (overlay input mode), the base game surface is
/// wallpaper-only: it never wins hit-test, so hover/click cannot steal focus back to it.
#[cfg(target_os = "linux")]
pub(super) fn hit_test_pointer_pane<'a>(
    instance: &'a WindowInstance,
    point: Point2D<f32, servo::DevicePixel>,
    scale_factor: f32,
    exclude_primary_game: bool,
) -> Option<&'a PaneInstance> {
    let mut sorted: Vec<_> = instance.panes.values().collect();
    sorted.sort_by_key(|p| -p.z_index);
    for pane in sorted {
        if exclude_primary_game
            && instance.primary_game_pane.as_deref() == Some(pane.id.as_str())
        {
            continue;
        }
        if !pane_accepts_pointer_input(pane) {
            continue;
        }
        let (px, py, pw, ph) = nest_pane_hit_rect(instance, pane, scale_factor);
        let rect = euclid::Rect::new(
            euclid::Point2D::new(px, py),
            euclid::Size2D::new(pw, ph),
        );
        if rect.contains(point) {
            return Some(pane);
        }
    }
    None
}

#[cfg(target_os = "linux")]
pub(super) fn nest_is_primary_game(instance: &WindowInstance, pane_id: &str) -> bool {
    instance.primary_game_pane.as_deref() == Some(pane_id)
}

/// Sticky keyboard/click focus for overlay surfaces. Does not follow the mouse.
#[cfg(target_os = "linux")]
pub(super) fn nest_set_keyboard_focus(instance: &mut WindowInstance, pane_id: &str) {
    // Shell chrome bars never accept text input; tapping the header OSK button
    // or nav rails must not steal keyboard/IME focus from Discord or other panes.
    if matches!(pane_id, "status" | "nav-left" | "nav-right") {
        return;
    }
    instance.active_pane_id = pane_id.to_string();
    if let Some(pane) = instance.panes.get(pane_id) {
        if let Some(ref ws) = pane.external_wayland_server {
            ws.lock().focus_pane(pane_id);
        }
    }
}

/// Notify atrium chrome when the active input device class changes (footer hints /
/// hide controller focus ring). Only emits on transition to avoid IPC spam.
#[cfg(target_os = "linux")]
pub(super) fn nest_note_input_device(
    instance: &mut WindowInstance,
    callback: &ThreadsafeFunction<(String, Vec<napi::bindgen_prelude::Buffer>), ErrorStrategy::Fatal>,
    window_id: &str,
    device: &str,
) {
    if instance.last_input_device.as_deref() == Some(device) {
        return;
    }
    instance.last_input_device = Some(device.to_string());
    push_host_ipc(
        callback,
        window_id,
        "nest-input-device",
        serde_json::json!({ "device": device }),
    );
}

/// Enter/leave game-only *host* input. Two independent shoe sets:
/// - Game nest seat stays live (pointer focus + constraints + cursor) so OW/menu
///   state keeps updating `game_*` shoes while chrome is open.
/// - Host window wears either game shoes or overlay shoes; swap only the host.
/// Overlay plugins (Discord) are the ones that lose xdg Activated in game mode
/// so desktop Notify still fires — the game can keep thinking it is focused.
#[cfg(target_os = "linux")]
pub(super) fn nest_apply_game_mode(
    instance: &mut WindowInstance,
    mode: bool,
    event_loop: Option<&ActiveEventLoop>,
) {
    let leaving_game = instance.game_mode && !mode;
    let entering_game = !instance.game_mode && mode;
    instance.game_mode = mode;
    if entering_game {
        // Fresh enter — no stale host-consumed press set or overlay resize state.
        instance.host_hotkey_pressed.clear();
        instance.overlay_resize_hover = None;
        instance.active_overlay_resize = None;
    }
    if let Some(ref ws) = instance.nested_compositor {
        // Nested compositor tracks host game-mode so new Discord toplevels never
        // grab Activated (which would silence session-bus Notify).
        ws.lock().set_host_game_mode(mode);
    }
    // Leaving game: drop nest keyboard so overlay/Servo can type. Pointer seat
    // on the primary stays put — tearing it down desynced OW cursor/lock shoes.
    if leaving_game {
        nest_release_all_external_keys(instance);
        if let Some(ref ws) = instance.nested_compositor {
            ws.lock().clear_keyboard_focus();
        }
        instance.host_hotkey_pressed.clear();
    }
    if mode {
        nest_release_all_external_buttons(instance, instance.window.scale_factor() as f32);
        nest_release_all_external_keys(instance);
        // Drop text-input before the game seat is restored. A late commit must
        // not type into the game, and game mode keeps the wl_keyboard path.
        nest_set_overlay_text_input(instance, false);
        // Overlay externals (Discord, …) must look unfocused so they emit desktop
        // Notify calls — we mirror those into atrium toasts via the dbus bridge.
        let game_id = instance.primary_game_pane.clone();
        let overlay_ids: Vec<String> = instance
            .panes
            .iter()
            .filter(|(id, p)| {
                p.external_wayland_server.is_some()
                    && game_id.as_deref() != Some(id.as_str())
            })
            .map(|(id, _)| id.clone())
            .collect();
        if let Some(ref ws) = instance.nested_compositor {
            let server = ws.lock();
            for id in &overlay_ids {
                server.set_pane_activated(id, false);
            }
            // Keyboard off overlays before re-seating the game.
            server.clear_keyboard_focus();
        }
        if let Some(ref gid) = game_id {
            if instance.active_pane_id != *gid
                && overlay_ids.iter().any(|id| id == &instance.active_pane_id)
            {
                instance.active_pane_id.clear();
            }
            nest_set_keyboard_focus(instance, gid);
            if let Some(ref ws) = instance.nested_compositor {
                // Affirm primary pointer seat (may already be there from overlay).
                // Second re-arm runs after keyboard focus is queued. A click in the
                // overlay destroyed the oneshot; Overwatch only recreates it once
                // the match has keyboard focus again. The earlier pass inside
                // SetHostGameMode still handles a lock that never left.
                ws.lock().focus_pane(gid);
                ws.lock().reactivate_primary_pointer_constraints();
            }
        }
        instance.hover_pane_id = None;
        // Overlay visual cache must not leak back onto the game host shoes.
        instance.nested_cursor = None;
        for id in &overlay_ids {
            crate::dbus_notify::set_source_pane_visible(id, false);
        }
        // Wear the live game shoes on the host (nest seat never went cold).
        nest_wear_game_pointer_shoes(instance, event_loop);
    } else {
        if is_gamescope_session() {
            instance.os_focused = true;
        }
        let game_id = instance.primary_game_pane.clone();
        let overlay_ids: Vec<String> = instance
            .panes
            .iter()
            .filter(|(id, p)| {
                p.external_wayland_server.is_some()
                    && game_id.as_deref() != Some(id.as_str())
            })
            .map(|(id, _)| id.clone())
            .collect();
        if nest_is_primary_game(instance, &instance.active_pane_id) {
            instance.active_pane_id.clear();
        }
        // Activate *visible* overlays so Chromium resumes painting. Do NOT clear
        // primary pointer focus or deactivate game constraints — game shoes stay
        // authoritative on the nest seat while host wears overlay shoes.
        if let Some(ref ws) = instance.nested_compositor {
            let server = ws.lock();
            for id in &overlay_ids {
                let visible = instance
                    .panes
                    .get(id)
                    .map(|p| p.is_visible || p.pending_visible)
                    .unwrap_or(false);
                server.set_pane_activated(id, visible);
            }
        }
        // Host overlay shoes — honestly drop game lock state before releasing grab.
        instance.game_pointer_constraint_active = false;
        nest_release_host_pointer_grab(instance);
        nest_clear_nested_cursor(instance);
        instance.nested_cursor = None;
        instance.window.set_cursor_visible(true);
        instance.window.set_cursor(CursorIcon::Default);
        instance.nested_cursor_applied = false;
        instance.force_scene_repaint = true;
        instance.window.request_redraw();
        // Route host cursor onto overlay chrome / Discord. Primary nest seat is
        // restored after leaving a Discord hit so the game stays "focused".
        if let Some(el) = event_loop {
            let scale = instance.window.scale_factor() as f32;
            let point = instance.last_mouse_pos;
            let wid = instance.window_id.clone();
            nest_route_cursor_moved(instance, el, &wid, point, scale);
            let overlay_seated = instance.hover_pane_id.as_ref().is_some_and(|id| {
                instance.primary_game_pane.as_deref() != Some(id.as_str())
                    && instance
                        .panes
                        .get(id)
                        .is_some_and(|p| p.external_wayland_server.is_some())
            });
            if !overlay_seated {
                if let Some((pane_id, x, y)) = instance.last_overlay_pointer.clone() {
                    let still_overlay = instance
                        .panes
                        .get(&pane_id)
                        .is_some_and(|p| {
                            p.external_wayland_server.is_some()
                                && (p.is_visible || p.pending_visible)
                        });
                    if still_overlay {
                        if let Some(ref ws) = instance.nested_compositor {
                            ws.lock().send_pointer_motion_to_pane(&pane_id, x, y);
                        }
                        instance.hover_pane_id = Some(pane_id.clone());
                        nest_set_keyboard_focus(instance, &pane_id);
                        nest_sync_nested_cursor_for_hover(instance, Some(el), true);
                    } else if let Some(ref ws) = instance.nested_compositor {
                        ws.lock().clear_pointer_focus();
                    }
                } else if let Some(ref ws) = instance.nested_compositor {
                    ws.lock().clear_pointer_focus();
                }
            } else if let Some(ref id) = instance.hover_pane_id.clone() {
                nest_set_keyboard_focus(instance, id);
            }
        }
        nest_seat_overlay_keyboard_target(instance);
        nest_set_overlay_text_input(instance, true);
        if is_gamescope_session() && instance.nested_compositor.is_some() {
            info!("[lotus-nest] overlay text-input on");
        }
    }
    nest_sync_evdev_mouse_capture(instance);
    nest_sync_evdev_touch_capture(instance);
}

/// Overlay view with nothing seated yet: the visible non-game client gets the
/// first text-input commit. A pane the pointer already chose is left alone.
#[cfg(target_os = "linux")]
pub(super) fn nest_seat_overlay_keyboard_target(instance: &mut WindowInstance) {
    if !instance.active_pane_id.is_empty()
        && !nest_is_primary_game(instance, &instance.active_pane_id)
    {
        return;
    }
    let game = instance.primary_game_pane.clone();
    let target = instance.panes.iter().find_map(|(id, pane)| {
        let overlay = game.as_deref() != Some(id.as_str())
            && pane.external_wayland_server.is_some()
            && (pane.is_visible || pane.pending_visible);
        overlay.then(|| id.clone())
    });
    if let Some(id) = target {
        nest_set_keyboard_focus(instance, &id);
    }
}

/// Gamescope text-input-v3 on the host surface, only while the overlay is up.
/// Desktop sessions stay untouched so a desktop OSK is not requested.
#[cfg(target_os = "linux")]
pub(super) fn nest_set_overlay_text_input(instance: &WindowInstance, enabled: bool) {
    if !is_gamescope_session() || instance.nested_compositor.is_none() {
        return;
    }
    instance
        .window
        .set_ime_purpose(winit::window::ImePurpose::Terminal);
    instance.window.set_ime_allowed(enabled);
    if !enabled {
        return;
    }
    let size = instance.window.inner_size();
    let y = size.height.saturating_sub(32);
    instance.window.set_ime_cursor_area(
        winit::dpi::PhysicalPosition::new(size.width / 2, y),
        winit::dpi::PhysicalSize::new(8, 24),
    );
}

#[cfg(target_os = "linux")]
pub(super) fn overlay_servo_key(ch: char) -> (servo::Key, servo::Code) {
    match ch {
        '\n' | '\r' => (
            servo::Key::Named(servo::NamedKey::Enter),
            servo::Code::Enter,
        ),
        '\t' => (servo::Key::Named(servo::NamedKey::Tab), servo::Code::Tab),
        '\u{8}' | '\u{7f}' => (
            servo::Key::Named(servo::NamedKey::Backspace),
            servo::Code::Backspace,
        ),
        _ => (
            servo::Key::Character(ch.to_string()),
            servo::Code::Unidentified,
        ),
    }
}

/// A text-input commit while the overlay is up. Wayland panes get keymap taps.
/// Servo chrome gets a character key. The game pane is never the target.
#[cfg(target_os = "linux")]
pub(super) fn nest_forward_overlay_text(instance: &mut WindowInstance, text: &str) {
    if text.is_empty() || !nest_in_overlay_input_mode(instance) {
        return;
    }
    let pane_id = instance.active_pane_id.clone();
    if pane_id.is_empty() || nest_is_primary_game(instance, &pane_id) {
        return;
    }
    let Some(pane) = instance.panes.get(&pane_id) else {
        return;
    };
    if let Some(ref input) = pane.external_wayland_input {
        input.send_text_to_pane(&pane_id, text);
        return;
    }
    if let Some(ref ws) = pane.external_wayland_server {
        ws.lock().send_text_to_pane(&pane_id, text);
        return;
    }
    if pane.is_remote {
        return;
    }
    for ch in text.chars() {
        let (key, code) = overlay_servo_key(ch);
        for state in [KeyState::Down, KeyState::Up] {
            pane.webview
                .notify_input_event(InputEvent::Keyboard(ServoKeyboardEvent::new_without_event(
                    state,
                    key.clone(),
                    code,
                    Location::Standard,
                    Modifiers::empty(),
                    false,
                    false,
                )));
        }
    }
}

/// Host Locked/Confined grab for FPS relative-only aim.
///
/// Driven solely by a real `zwp_pointer_constraints` lock/confine shoe — **not**
/// by a hidden nest cursor. Unity/Wine soft-cursor UIs (RoR2 menus, etc.) hide
/// the OS cursor and still need absolute `wl_pointer.motion`; treating hide as
/// lock starved absolute motion and only teleported on click.
#[cfg(target_os = "linux")]
pub(super) fn nest_want_host_pointer_grab(instance: &WindowInstance) -> bool {
    instance.game_mode
        && instance.nested_compositor.is_some()
        && instance.game_pointer_constraint_active
}

#[cfg(target_os = "linux")]
pub(super) fn nest_sync_evdev_mouse_capture(instance: &WindowInstance) {
    let active = instance.game_mode && instance.host_pointer_grabbed && instance.os_focused;
    crate::evdev_mouse::set_capture_active(active);
}

#[cfg(target_os = "linux")]
pub(super) fn nest_sync_evdev_touch_capture(instance: &WindowInstance) {
    let has_visible_game_touch_pane = instance.game_mode
        && instance
            .panes
            .values()
            .any(|p| p.is_visible && p.game_mode_touch);
    let active = (nest_in_overlay_input_mode(instance) || has_visible_game_touch_pane)
        && instance.os_focused;
    crate::evdev_touch::set_active(active);
}

#[cfg(target_os = "linux")]
pub(super) fn nest_release_host_pointer_grab(instance: &mut WindowInstance) {
    use winit::window::CursorGrabMode;
    if instance.host_pointer_grabbed {
        let _ = instance.window.set_cursor_grab(CursorGrabMode::None);
        instance.host_pointer_grabbed = false;
        info!("[lotus-nest] host pointer grab off (overlay / unlocked)");
    }
    nest_sync_evdev_mouse_capture(instance);
}

/// Match host CursorGrab to game shoes while in game mode.
#[cfg(target_os = "linux")]
pub(super) fn nest_sync_pointer_grab(instance: &mut WindowInstance) {
    use winit::window::CursorGrabMode;
    let want = nest_want_host_pointer_grab(instance);
    if want == instance.host_pointer_grabbed {
        if want {
            instance.window.set_cursor_visible(false);
        }
        nest_sync_evdev_mouse_capture(instance);
        return;
    }
    if want {
        let grabbed = instance
            .window
            .set_cursor_grab(CursorGrabMode::Locked)
            .or_else(|_| instance.window.set_cursor_grab(CursorGrabMode::Confined));
        match grabbed {
            Ok(()) => {
                instance.window.set_cursor_visible(false);
                instance.host_pointer_grabbed = true;
                info!(
                    "[lotus-nest] host pointer grab on (constraint={} cursor_hidden={})",
                    instance.game_pointer_constraint_active, instance.game_cursor_hidden
                );
            }
            Err(err) => {
                warn!(
                    "[lotus-nest] host pointer grab failed (relative aim may be soft): {:?}",
                    err
                );
                instance.host_pointer_grabbed = false;
            }
        }
        nest_sync_evdev_mouse_capture(instance);
    } else {
        nest_release_host_pointer_grab(instance);
    }
}

/// Record primary-game cursor into sticky shoes (never touches overlay Discord state).
///
/// Cursor visual and pointer-constraint shoes are independent. Overwatch's flow is
/// documented (Xwayland: confine + hidden cursor → relative lock): custom → lock
/// (load) → custom buffer again (hero select) → lock + hide (match). Clearing the
/// lock shoe on a visible custom cursor desynced host grab from nest: match then
/// hid without a fresh NestedPointerLock, leaving hidden+unlocked (no aim).
#[cfg(target_os = "linux")]
pub(super) fn nest_record_game_cursor(instance: &mut WindowInstance, cursor: &crate::wayland::NestedCursor) {
    instance.game_cursor = Some(cursor.clone());
    instance.game_cursor_hidden = matches!(cursor, crate::wayland::NestedCursor::Hidden);
}

/// Apply only the game cursor visual (no host grab). Used on F12 enter before
/// nest seat re-enter completes.
#[cfg(target_os = "linux")]
pub(super) fn nest_wear_game_cursor_shoe(
    instance: &mut WindowInstance,
    event_loop: Option<&ActiveEventLoop>,
) {
    if instance.game_cursor_hidden {
        instance.window.set_cursor_visible(false);
        instance.nested_cursor_applied = true;
        return;
    }
    if let (Some(el), Some(cursor)) = (event_loop, instance.game_cursor.clone()) {
        nest_paint_host_cursor(instance, el, &cursor);
    } else {
        nest_clear_nested_cursor(instance);
    }
}

/// Apply the game's sticky shoes to the host (grab + cursor visual).
///
/// Hide-without-lock: suppress the host cursor chrome but keep absolute
/// CursorMoved flowing (soft-cursor games). Lock shoe: grab + relative-only.
///
/// Xwayland locks relative motion when confined *and* the cursor is hidden —
/// always hide the host cursor while the constraint shoe is on (OW match /
/// load). Unlocked + custom paints the hero-select / menu cursor.
#[cfg(target_os = "linux")]
pub(super) fn nest_wear_game_pointer_shoes(
    instance: &mut WindowInstance,
    event_loop: Option<&ActiveEventLoop>,
) {
    nest_sync_pointer_grab(instance);
    if instance.host_pointer_grabbed || instance.game_pointer_constraint_active {
        // Constraint shoe owns visibility: do not paint a stale Custom over a
        // lock (that undoes Xwayland's hide→relative upgrade).
        instance.window.set_cursor_visible(false);
        instance.nested_cursor_applied = true;
        return;
    }
    nest_wear_game_cursor_shoe(instance, event_loop);
}

#[cfg(target_os = "linux")]
pub(super) fn clamp_nested_pointer_coords(x: f64, y: f64, bw: f64, bh: f64) -> (f64, f64) {
    let max_x = (bw - 1.0).max(0.0);
    let max_y = (bh - 1.0).max(0.0);
    (x.clamp(0.0, max_x), y.clamp(0.0, max_y))
}

#[cfg(target_os = "linux")]
pub(super) fn nest_pointer_coords(
    instance: &WindowInstance,
    pane: &PaneInstance,
    point: Point2D<f32, servo::DevicePixel>,
    scale_factor: f32,
) -> (f64, f64) {
    let (px, py, pw, ph) = nest_pane_hit_rect(instance, pane, scale_factor);
    let lx = (point.x - px) as f64;
    let ly = (point.y - py) as f64;
    // Map host pane pixels → client buffer using the same contain-fit as composite.
    if let Some(ref slot) = pane.external_surface_slot {
        let guard = slot.lock();
        let (cx, cy, cw, ch) = guard.effective_content_rect();
        let bw = cw.max(1) as f64;
        let bh = ch.max(1) as f64;
        if pw > 1.0 && ph > 1.0 {
            let pane_ar = pw as f64 / ph as f64;
            let buf_ar = bw / bh;
            let (sx, sy) = if (pane_ar - buf_ar).abs() < 0.02 {
                (lx * bw / pw as f64, ly * bh / ph as f64)
            } else if buf_ar > pane_ar {
                let content_h = pw as f64 / buf_ar;
                let y0 = (ph as f64 - content_h) * 0.5;
                (lx * bw / pw as f64, (ly - y0) * bh / content_h)
            } else {
                let content_w = ph as f64 * buf_ar;
                let x0 = (pw as f64 - content_w) * 0.5;
                ((lx - x0) * bw / content_w, ly * bh / ph as f64)
            };
            let (clamped_x, clamped_y) = clamp_nested_pointer_coords(sx, sy, bw, bh);
            return (cx as f64 + clamped_x, cy as f64 + clamped_y);
        }
        let (clamped_x, clamped_y) = clamp_nested_pointer_coords(lx, ly, bw, bh);
        return (cx as f64 + clamped_x, cy as f64 + clamped_y);
    }
    clamp_nested_pointer_coords(lx, ly, pw as f64, ph as f64)
}

#[cfg(target_os = "linux")]
pub(super) fn nest_in_overlay_input_mode(instance: &WindowInstance) -> bool {
    instance.nested_compositor.is_some() && !instance.game_mode
}

/// Nested atrium/gamescope host: outer window chrome resize is wrong (and fights
/// Discord/Chromium CSD). Use host frameless edge resize only for plain lotus windows.
pub(super) fn nest_owns_host_window(instance: &WindowInstance) -> bool {
    #[cfg(target_os = "linux")]
    {
        instance.nested_compositor.is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = instance;
        false
    }
}

/// Nested-client resize shapes must not paint onto the host.
/// Atrium owns overlay/gutter grips via `set_cursor(cursor_for_edge)` directly;
/// GTK/Chromium CSD (incl. ColResize from `sb_h_double_arrow`) would otherwise
/// stick after leaving a host grip when `nest_sync` re-applies a stale bag.
pub(super) fn nest_is_window_chrome_resize_cursor(icon: CursorIcon) -> bool {
    matches!(
        icon,
        CursorIcon::NwResize
            | CursorIcon::NeResize
            | CursorIcon::SwResize
            | CursorIcon::SeResize
            | CursorIcon::NResize
            | CursorIcon::SResize
            | CursorIcon::EResize
            | CursorIcon::WResize
            | CursorIcon::ColResize
            | CursorIcon::RowResize
            | CursorIcon::NeswResize
            | CursorIcon::NwseResize
    )
}

#[cfg(target_os = "linux")]
pub(super) fn nest_named_cursor_icon(name: &str) -> CursorIcon {
    let icon = name.parse::<CursorIcon>().unwrap_or_else(|_| match name {
        "dnd-ask" => CursorIcon::Copy,
        "all-resize" => CursorIcon::Move,
        // Xcursor legacy aliases commonly used by Wine/Proton themes.
        "left_ptr" | "arrow" | "top_left_arrow" => CursorIcon::Default,
        "hand2" | "hand1" | "hand" | "pointing_hand" => CursorIcon::Pointer,
        "xterm" | "ibeam" => CursorIcon::Text,
        "watch" => CursorIcon::Wait,
        "left_ptr_watch" | "half-busy" => CursorIcon::Progress,
        "sb_h_double_arrow" | "h_double_arrow" => CursorIcon::ColResize,
        "sb_v_double_arrow" | "v_double_arrow" => CursorIcon::RowResize,
        "fleur" | "size_all" => CursorIcon::Move,
        "pirate" | "crossed_circle" => CursorIcon::NotAllowed,
        // Chromium CSD grip names that may not parse as CursorIcon.
        "nw-resize" | "ne-resize" | "sw-resize" | "se-resize" | "n-resize" | "s-resize"
        | "e-resize" | "w-resize" | "nwse-resize" | "nesw-resize"
        | "top_left_corner" | "top_right_corner" | "bottom_left_corner" | "bottom_right_corner"
        | "left_side" | "right_side" | "top_side" | "bottom_side" => CursorIcon::Default,
        _ => CursorIcon::Default,
    });
    if nest_is_window_chrome_resize_cursor(icon) {
        CursorIcon::Default
    } else {
        icon
    }
}

/// Paint a nested cursor onto the host window (visual only — no game-shoe updates).
#[cfg(target_os = "linux")]
pub(super) fn nest_paint_host_cursor(
    instance: &mut WindowInstance,
    event_loop: &ActiveEventLoop,
    cursor: &crate::wayland::NestedCursor,
) {
    use winit::window::{Cursor, CustomCursor};
    instance.nested_cursor = Some(cursor.clone());
    match cursor {
        crate::wayland::NestedCursor::Hidden => {
            instance.window.set_cursor_visible(false);
            instance.nested_cursor_applied = true;
        }
        crate::wayland::NestedCursor::Named(name) => {
            instance.window.set_cursor_visible(true);
            instance.window.set_cursor(nest_named_cursor_icon(name));
            instance.nested_cursor_applied = true;
        }
        crate::wayland::NestedCursor::Custom {
            rgba,
            width,
            height,
            hotspot_x,
            hotspot_y,
        } => {
            if *width == 0 || *height == 0 {
                instance.window.set_cursor_visible(true);
                instance.window.set_cursor(CursorIcon::Default);
                instance.nested_cursor_applied = true;
                return;
            }
            match CustomCursor::from_rgba(
                rgba.clone(),
                *width,
                *height,
                *hotspot_x,
                *hotspot_y,
            ) {
                Ok(source) => {
                    let custom = event_loop.create_custom_cursor(source);
                    instance.window.set_cursor_visible(true);
                    instance.window.set_cursor(Cursor::Custom(custom));
                    instance.nested_cursor_applied = true;
                }
                Err(err) => {
                    warn!("[lotus-nest] nested custom cursor rejected: {:?}", err);
                    instance.window.set_cursor_visible(true);
                    instance.window.set_cursor(CursorIcon::Default);
                    instance.nested_cursor_applied = true;
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn nest_clear_nested_cursor(instance: &mut WindowInstance) {
    if instance.nested_cursor_applied {
        instance.window.set_cursor_visible(true);
        instance.window.set_cursor(CursorIcon::Default);
        instance.nested_cursor_applied = false;
    }
}

/// Re-apply the last nested host visual when the pointer is over an external pane.
#[cfg(target_os = "linux")]
pub(super) fn nest_sync_nested_cursor_for_hover(
    instance: &mut WindowInstance,
    event_loop: Option<&ActiveEventLoop>,
    over_external: bool,
) {
    if over_external {
        if instance.nested_cursor_applied {
            return;
        }
        if let (Some(el), Some(cursor)) = (event_loop, instance.nested_cursor.clone()) {
            nest_paint_host_cursor(instance, el, &cursor);
        }
    } else {
        nest_clear_nested_cursor(instance);
    }
}

#[cfg(target_os = "linux")]
pub(super) fn resolve_overlay_drag_capture<'a>(
    is_mouse_down: bool,
    last_mouse_down_pane_id: Option<&'a str>,
    active_touches: &'a HashMap<u64, String>,
    primary_game_pane: Option<&str>,
) -> Option<&'a str> {
    let candidate = if is_mouse_down {
        last_mouse_down_pane_id
    } else {
        active_touches.values().next().map(|s| s.as_str())
    };
    candidate.filter(|id| primary_game_pane != Some(*id))
}

#[cfg(target_os = "linux")]
pub(super) fn nest_release_all_external_buttons(instance: &mut WindowInstance, scale_factor: f32) {
    let pressed = std::mem::take(&mut instance.pressed_external_buttons);
    for (pane_id, evdev) in pressed {
        let target = instance.panes.get(&pane_id).and_then(|pane| {
            if pane.external_wayland_input.is_none() && pane.external_wayland_server.is_none() {
                return None;
            }
            let (wx, wy) = nest_pointer_coords(instance, pane, instance.last_mouse_pos, scale_factor);
            Some((
                pane.external_wayland_input.clone(),
                pane.external_wayland_server.clone(),
                wx,
                wy,
            ))
        });
        if let Some((ext_input, ext_ws, wx, wy)) = target {
            if let Some(input) = ext_input {
                input.send_pointer_button_to_pane(&pane_id, wx, wy, evdev, false);
            } else if let Some(ws) = ext_ws {
                ws.lock().send_pointer_button_to_pane(&pane_id, wx, wy, evdev, false);
            }
        }
    }
    instance.is_mouse_down = false;
    instance.last_mouse_down_pane_id = None;
    instance.pressed_mouse_buttons.clear();
    instance.active_touches.clear();
}

#[cfg(target_os = "linux")]
pub(super) fn track_external_key(instance: &mut WindowInstance, pane_id: &str, keycode: u32, pressed: bool) {
    if pressed {
        if !instance
            .pressed_external_keys
            .iter()
            .any(|(id, kc)| id == pane_id && *kc == keycode)
        {
            instance
                .pressed_external_keys
                .push((pane_id.to_string(), keycode));
        }
    } else {
        instance
            .pressed_external_keys
            .retain(|(id, kc)| !(id == pane_id && *kc == keycode));
    }
}

#[cfg(target_os = "linux")]
pub(super) fn nest_release_all_external_keys(instance: &mut WindowInstance) {
    let pressed = std::mem::take(&mut instance.pressed_external_keys);
    for (pane_id, keycode) in pressed {
        if let Some(pane) = instance.panes.get(&pane_id) {
            if let Some(ref input) = pane.external_wayland_input {
                input.send_keyboard_to_pane(&pane_id, keycode, false);
            } else if let Some(ref ws) = pane.external_wayland_server {
                ws.lock().send_keyboard_to_pane(&pane_id, keycode, false);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn evdev_touch_viewport() -> (f64, f64, f64, f64) {
    if let Some(ref raw) = crate::nest_config::get().touch_viewport {
        let vals: Vec<f64> = raw
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<f64>().ok())
            .collect();
        if vals.len() == 4
            && vals.iter().all(|v| v.is_finite())
            && vals[2] > 0.0
            && vals[3] > 0.0
        {
            return (vals[0], vals[1], vals[2], vals[3]);
        }
        warn!("[evdev-touch] invalid touch_viewport={raw:?}");
    }
    (0.0, 0.0, 1.0, 1.0)
}

#[cfg(target_os = "linux")]
pub(super) fn evdev_norm_to_window_physical(
    norm_x: f64,
    norm_y: f64,
    inner: WinitPhysicalSize<u32>,
) -> Point2D<f32, DevicePixel> {
    let (vx, vy, vw, vh) = evdev_touch_viewport();
    let lx = ((norm_x - vx) / vw).clamp(0.0, 1.0);
    let ly = ((norm_y - vy) / vh).clamp(0.0, 1.0);
    Point2D::new(
        (lx * inner.width.max(1) as f64) as f32,
        (ly * inner.height.max(1) as f64) as f32,
    )
}

#[cfg(target_os = "linux")]
pub(super) fn nest_flush_touch_frame(instance: &WindowInstance) {
    if let Some(ref input) = instance.wayland_input {
        input.send_touch_frame();
    } else if let Some(ref ws) = instance.nested_compositor {
        ws.lock().send_touch_frame();
    }
}

pub(super) fn nest_cancel_active_touches(instance: &mut WindowInstance, uuid: &str) {
    let active = std::mem::take(&mut instance.active_touches);
    if active.is_empty() {
        return;
    }
    #[cfg(target_os = "linux")]
    let mut sent_wl_cancel = false;
    for (touch_id, pane_id) in active {
        if let Some(pane) = instance.panes.get_mut(&pane_id) {
            #[cfg(target_os = "linux")]
            if pane.external_wayland_input.is_some() || pane.external_wayland_server.is_some() {
                if !sent_wl_cancel {
                    if let Some(ref input) = pane.external_wayland_input {
                        input.send_touch_cancel();
                    } else if let Some(ref ws) = pane.external_wayland_server {
                        ws.lock().send_touch_cancel();
                    }
                    sent_wl_cancel = true;
                }
                continue;
            }
            if pane.is_remote {
                if let Some(fd) = pane.remote_input_fd {
                    let surface_id = format!("{}:{}", uuid, pane.id);
                    let msg = serde_json::json!({
                        "type": "Input",
                        "event": {
                            "kind": "TouchCancel",
                            "action": 3,
                            "surface_id": surface_id,
                            "touch_id": touch_id,
                            "x": 0.0,
                            "y": 0.0,
                            "modifiers": instance.modifiers.bits(),
                        }
                    })
                    .to_string();
                    forward_remote_input(fd, &msg);
                }
            } else {
                pane.webview.notify_input_event(InputEvent::Touch(TouchEvent::new(
                    TouchEventType::Cancel,
                    TouchId(touch_id as i32),
                    servo::WebViewPoint::Device(Point2D::new(0.0, 0.0)),
                    TouchPointerType::Touch,
                )));
                pane.needs_repaint = true;
                pane.needs_repaint_since.get_or_insert_with(std::time::Instant::now);
            }
        }
    }
    instance.window.request_redraw();
}

/// Dispatch a single touch event (from native winit or passive evdev).
/// Returns `true` if a `wl_touch` down/motion/up was queued on an external Wayland pane
/// (caller should emit `nest_flush_touch_frame` once per `SYN_REPORT` frame).
pub(super) fn dispatch_touch_point(
    instance: &mut WindowInstance,
    callback: &ThreadsafeFunction<(String, Vec<napi::bindgen_prelude::Buffer>), ErrorStrategy::Fatal>,
    uuid: &str,
    touch_id: u64,
    phase: winit::event::TouchPhase,
    point: Point2D<f32, DevicePixel>,
    time_ms: u32,
    scale_factor: f32,
    allow_primary_fallback: bool,
) -> bool {
    instance.last_mouse_pos = point;

    #[cfg(target_os = "linux")]
    if nest_in_overlay_input_mode(instance) {
        nest_note_input_device(instance, callback, uuid, "touch");
    }

    if phase == winit::event::TouchPhase::Started {
        if instance.active_select.is_some() {
            let overlay_pane = instance.panes.get("__lotus_select_overlay");
            let is_inside_overlay = overlay_pane
                .map(|p| {
                    if !pane_accepts_pointer_input(p) {
                        return false;
                    }
                    let (px, py, pw, ph) = p.input_physical_rect(scale_factor);
                    let rect = euclid::Rect::new(
                        euclid::Point2D::new(px, py),
                        euclid::Size2D::new(pw, ph),
                    );
                    rect.contains(point)
                })
                .unwrap_or(false);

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
                        let _ = proxy.send_event(EngineCommand::IpcMessage(uuid.to_string(), msg));
                    }
                }
            }
        }
    }

    let target_id = if phase == winit::event::TouchPhase::Started {
        let tid = {
            #[cfg(target_os = "linux")]
            {
                if instance.game_mode {
                    let mut sorted: Vec<_> = instance.panes.values().collect();
                    sorted.sort_by_key(|p| -p.z_index);
                    let game_touch_hit = sorted.into_iter().find_map(|pane| {
                        if instance.primary_game_pane.as_deref() == Some(pane.id.as_str()) {
                            return None;
                        }
                        if !pane.is_visible || !pane.game_mode_touch {
                            return None;
                        }
                        let (px, py, pw, ph) = nest_pane_hit_rect(instance, pane, scale_factor);
                        let rect = euclid::Rect::new(
                            euclid::Point2D::new(px, py),
                            euclid::Size2D::new(pw, ph),
                        );
                        if rect.contains(point) {
                            Some(pane.id.clone())
                        } else {
                            None
                        }
                    });
                    if game_touch_hit.is_some() {
                        game_touch_hit
                    } else if allow_primary_fallback {
                        instance.primary_game_pane.clone()
                    } else {
                        None
                    }
                } else {
                    hit_test_pointer_pane(instance, point, scale_factor, true)
                        .map(|p| p.id.clone())
                        .or_else(|| {
                            hit_test_pointer_pane(instance, point, scale_factor, false)
                                .map(|p| p.id.clone())
                        })
                }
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
                    if rect.contains(point) {
                        Some(pane.id.clone())
                    } else {
                        None
                    }
                })
            }
        };
        if let Some(ref pid) = tid {
            instance.active_touches.insert(touch_id, pid.clone());
            #[cfg(target_os = "linux")]
            if !instance.game_mode {
                nest_set_keyboard_focus(instance, pid);
            }
        }
        tid
    } else {
        instance.active_touches.get(&touch_id).cloned()
    };

    if phase == winit::event::TouchPhase::Ended || phase == winit::event::TouchPhase::Cancelled {
        instance.active_touches.remove(&touch_id);
    }

    let Some(pane_id) = target_id else {
        return false;
    };

    #[cfg(target_os = "linux")]
    let touch_layout = instance.panes.get(&pane_id).map(|p| {
        let ext = if p.external_wayland_input.is_some() || p.external_wayland_server.is_some() {
            let (mx, my) = nest_pointer_coords(instance, p, point, scale_factor);
            Some((
                p.external_wayland_input.clone(),
                p.external_wayland_server.clone(),
                mx,
                my,
            ))
        } else {
            None
        };
        (nest_pane_hit_rect(instance, p, scale_factor), ext)
    });

    #[cfg(target_os = "linux")]
    if let Some((ext_input, ext_ws, mx, my)) =
        touch_layout.as_ref().and_then(|(_, ext)| ext.clone())
    {
        let allow_native_wl_touch = nest_in_overlay_input_mode(instance)
            || (instance.game_mode
                && instance
                    .panes
                    .get(&pane_id)
                    .is_some_and(|p| p.game_mode_touch));
        if allow_native_wl_touch {
            let slot = touch_id as u32;
            let needs_frame = match phase {
                winit::event::TouchPhase::Started => {
                    if let Some(ref input) = ext_input {
                        input.send_touch_down_to_pane(&pane_id, slot, mx, my, time_ms);
                    } else if let Some(ref ws) = ext_ws {
                        ws.lock()
                            .send_touch_down_to_pane(&pane_id, slot, mx, my, time_ms);
                    }
                    true
                }
                winit::event::TouchPhase::Moved => {
                    if let Some(ref input) = ext_input {
                        input.send_touch_motion_to_pane(&pane_id, slot, mx, my, time_ms);
                    } else if let Some(ref ws) = ext_ws {
                        ws.lock()
                            .send_touch_motion_to_pane(&pane_id, slot, mx, my, time_ms);
                    }
                    true
                }
                winit::event::TouchPhase::Ended => {
                    if let Some(ref input) = ext_input {
                        input.send_touch_up(slot, time_ms);
                    } else if let Some(ref ws) = ext_ws {
                        ws.lock().send_touch_up(slot, time_ms);
                    }
                    true
                }
                winit::event::TouchPhase::Cancelled => {
                    if let Some(ref input) = ext_input {
                        input.send_touch_cancel();
                    } else if let Some(ref ws) = ext_ws {
                        ws.lock().send_touch_cancel();
                    }
                    false
                }
            };
            instance.window.request_redraw();
            return needs_frame;
        }

        // Game mode fallback (desktop winit touch): preserve pointer-click emulation.
        let is_down = phase == winit::event::TouchPhase::Started;
        let is_up = phase == winit::event::TouchPhase::Ended
            || phase == winit::event::TouchPhase::Cancelled;
        if let Some(ref input) = ext_input {
            input.send_pointer_motion_to_pane(&pane_id, mx, my);
        } else if let Some(ref ws) = ext_ws {
            ws.lock().send_pointer_motion_to_pane(&pane_id, mx, my);
        }
        instance.last_overlay_pointer = Some((pane_id.clone(), mx, my));
        const BTN_LEFT: u32 = 0x110;
        if is_down {
            if !instance
                .pressed_external_buttons
                .iter()
                .any(|(id, b)| id == &pane_id && *b == BTN_LEFT)
            {
                instance
                    .pressed_external_buttons
                    .push((pane_id.clone(), BTN_LEFT));
                if let Some(ref input) = ext_input {
                    input.send_pointer_button_to_pane(&pane_id, mx, my, BTN_LEFT, true);
                } else if let Some(ref ws) = ext_ws {
                    ws.lock()
                        .send_pointer_button_to_pane(&pane_id, mx, my, BTN_LEFT, true);
                }
            }
        } else if is_up && !instance.active_touches.values().any(|id| id == &pane_id) {
            instance
                .pressed_external_buttons
                .retain(|(id, b)| !(id == &pane_id && *b == BTN_LEFT));
            if let Some(ref input) = ext_input {
                input.send_pointer_button_to_pane(&pane_id, mx, my, BTN_LEFT, false);
            } else if let Some(ref ws) = ext_ws {
                ws.lock()
                    .send_pointer_button_to_pane(&pane_id, mx, my, BTN_LEFT, false);
            }
        }
        instance.window.request_redraw();
        return false;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = time_ms;

    if let Some(pane) = instance.panes.get_mut(&pane_id) {
        #[cfg(target_os = "linux")]
        let (px, py, pw, ph) = touch_layout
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
                let (kind, action) = match phase {
                    winit::event::TouchPhase::Started => ("TouchDown", 0),
                    winit::event::TouchPhase::Moved => ("TouchMove", 1),
                    winit::event::TouchPhase::Ended => ("TouchUp", 2),
                    winit::event::TouchPhase::Cancelled => ("TouchCancel", 3),
                };
                let msg = serde_json::json!({
                    "type": "Input",
                    "event": {
                        "kind": kind,
                        "action": action,
                        "surface_id": surface_id,
                        "touch_id": touch_id,
                        "x": translated_point.x,
                        "y": translated_point.y,
                        "modifiers": instance.modifiers.bits(),
                    }
                })
                .to_string();
                forward_remote_input(fd, &msg);
            }
        } else {
            let event_type = match phase {
                winit::event::TouchPhase::Started => TouchEventType::Down,
                winit::event::TouchPhase::Moved => TouchEventType::Move,
                winit::event::TouchPhase::Ended => TouchEventType::Up,
                winit::event::TouchPhase::Cancelled => TouchEventType::Cancel,
            };
            pane.webview.notify_input_event(InputEvent::Touch(TouchEvent::new(
                event_type,
                TouchId(touch_id as i32),
                servo::WebViewPoint::Device(translated_point),
                TouchPointerType::Touch,
            )));
            pane.needs_repaint = true;
            pane.needs_repaint_since
                .get_or_insert_with(std::time::Instant::now);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (pw, ph);
        }
        instance.window.request_redraw();
    }
    false
}

#[cfg(target_os = "linux")]
pub(super) fn nest_route_servo_or_remote_motion(
    instance: &mut WindowInstance,
    uuid: &str,
    target_id: &str,
    point: Point2D<f32, servo::DevicePixel>,
    scale_factor: f32,
) {
    let translated = if let Some(pane) = instance.panes.get(target_id) {
        let (px, py, _pw, _ph) = nest_pane_hit_rect(instance, pane, scale_factor);
        Point2D::new(point.x - px, point.y - py)
    } else {
        return;
    };
    if let Some(pane) = instance.panes.get(target_id) {
        if pane.is_remote {
            if let Some(fd) = pane.remote_input_fd {
                let surface_id = format!("{}:{}", uuid, pane.id);
                let msg = serde_json::json!({
                    "type": "Input",
                    "event": {
                        "kind": "MouseMove",
                        "surface_id": surface_id,
                        "generation": 1,
                        "x": translated.x,
                        "y": translated.y,
                        "modifiers": instance.modifiers.bits(),
                    }
                })
                .to_string();
                forward_remote_input(fd, &msg);
            }
        } else {
            pane.webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
                servo::WebViewPoint::Device(translated),
            )));
        }
    }
}

/// Route cursor movement in atrium HUD/overlay mode (z-ordered hit test).
/// Updates hover + pointer only — never steals sticky keyboard focus (`active_pane_id`).
/// Never feeds the primary game: overlay owns the seat until game mode returns.
#[cfg(target_os = "linux")]
pub(super) fn nest_route_cursor_moved(
    instance: &mut WindowInstance,
    event_loop: &ActiveEventLoop,
    uuid: &str,
    point: Point2D<f32, servo::DevicePixel>,
    scale_factor: f32,
) {
    if let Some(cap_id) = resolve_overlay_drag_capture(
        instance.is_mouse_down,
        instance.last_mouse_down_pane_id.as_deref(),
        &instance.active_touches,
        instance.primary_game_pane.as_deref(),
    )
    .filter(|id| instance.panes.contains_key(*id))
    .map(|s| s.to_string())
    {
        let external_drag = instance.panes.get(&cap_id).and_then(|pane| {
            if pane.external_wayland_server.is_none() && pane.external_wayland_input.is_none() {
                return None;
            }
            let (tx, ty) = nest_pointer_coords(instance, pane, point, scale_factor);
            Some((
                pane.external_wayland_input.clone(),
                pane.external_wayland_server.clone(),
                tx,
                ty,
            ))
        });
        if let Some((input, ws, tx, ty)) = external_drag {
            if let Some(ref input) = input {
                input.send_pointer_motion_to_pane(&cap_id, tx, ty);
            } else if let Some(ref ws) = ws {
                ws.lock().send_pointer_motion_to_pane(&cap_id, tx, ty);
            }
            instance.last_overlay_pointer = Some((cap_id, tx, ty));
        } else {
            nest_route_servo_or_remote_motion(instance, uuid, &cap_id, point, scale_factor);
        }
        return;
    }

    let prev_hover = instance.hover_pane_id.clone();
    let prev_was_external = prev_hover.as_ref().is_some_and(|id| {
        instance
            .panes
            .get(id)
            .map(|p| p.external_wayland_server.is_some() || p.external_wayland_input.is_some())
            .unwrap_or(false)
    });
    let Some(hover_id) =
        hit_test_pointer_pane(instance, point, scale_factor, true).map(|p| p.id.clone())
    else {
        instance.hover_pane_id = None;
        nest_clear_nested_cursor(instance);
        // Over empty/game wallpaper — leave Discord, keep primary unfocused while overlay is up.
        if prev_was_external {
            if let Some(ref ws) = instance.nested_compositor {
                ws.lock().clear_pointer_focus();
            }
        }
        return;
    };
    let entered = prev_hover.as_deref() != Some(hover_id.as_str());
    instance.hover_pane_id = Some(hover_id.clone());
    let hovering_primary = instance.primary_game_pane.as_deref() == Some(hover_id.as_str());
    let external_motion = instance.panes.get(&hover_id).and_then(|pane| {
        if pane.external_wayland_server.is_none() && pane.external_wayland_input.is_none() {
            return None;
        }
        let input = pane.external_wayland_input.clone();
        let ws = pane.external_wayland_server.clone();
        let (tx, ty) = nest_pointer_coords(instance, pane, point, scale_factor);
        Some((input, ws, tx, ty))
    });
    if let Some((input, ws, tx, ty)) = external_motion {
        // Overlay must never feed host motion or reseat pointer focus into the primary game.
        if hovering_primary {
            instance.hover_pane_id = None;
            nest_clear_nested_cursor(instance);
            if prev_was_external {
                if let Some(ref nest) = instance.nested_compositor {
                    nest.lock().clear_pointer_focus();
                }
            }
            return;
        }
        // Seat WL keyboard when the pointer enters an external TUI (Ghostty) so
        // typing works without an extra click after dock focus / F9.
        if entered {
            nest_set_keyboard_focus(instance, &hover_id);
        }
        if let Some(ref input) = input {
            input.send_pointer_motion_to_pane(&hover_id, tx, ty);
        } else if let Some(ref ws) = ws {
            ws.lock().send_pointer_motion_to_pane(&hover_id, tx, ty);
        }
        instance.last_overlay_pointer = Some((hover_id.clone(), tx, ty));
        nest_sync_nested_cursor_for_hover(instance, Some(event_loop), true);
        return;
    }
    // Left nested overlay surface → Servo/HUD owns the host cursor.
    nest_clear_nested_cursor(instance);
    if prev_was_external {
        if let Some(ref ws) = instance.nested_compositor {
            ws.lock().clear_pointer_focus();
        }
    }
    nest_route_servo_or_remote_motion(instance, uuid, &hover_id, point, scale_factor);
}

#[cfg(target_os = "linux")]
pub(super) fn nest_resolve_button_target(
    instance: &WindowInstance,
    button: winit::event::MouseButton,
    is_pressed: bool,
    scale_factor: f32,
) -> Option<String> {
    if is_pressed {
        hit_test_pointer_pane(instance, instance.last_mouse_pos, scale_factor, true)
            .map(|p| p.id.clone())
    } else {
        instance
            .pressed_mouse_buttons
            .iter()
            .rfind(|(b, _)| *b == button)
            .map(|(_, id)| id.clone())
            .or_else(|| instance.last_mouse_down_pane_id.clone())
    }
}

#[cfg(target_os = "linux")]
pub(super) fn nest_route_mouse_button(
    instance: &mut WindowInstance,
    event_loop: &ActiveEventLoop,
    uuid: &str,
    button: winit::event::MouseButton,
    is_pressed: bool,
    scale_factor: f32,
) {
    let Some(target_id) = nest_resolve_button_target(instance, button, is_pressed, scale_factor)
    else {
        return;
    };
    if is_pressed {
        let target_is_external = instance.panes.get(&target_id).is_some_and(|p| {
            p.external_wayland_server.is_some() || p.external_wayland_input.is_some()
        });
        if let Some(ref ws) = instance.nested_compositor {
            ws.lock().dismiss_popups_except(if target_is_external {
                Some(target_id.as_str())
            } else {
                None
            });
        }
        instance
            .pressed_mouse_buttons
            .retain(|(b, _)| *b != button);
        instance
            .pressed_mouse_buttons
            .push((button, target_id.clone()));
        instance.last_mouse_down_pane_id = Some(target_id.clone());
        instance.is_mouse_down = true;
        // Click-to-focus: sticky until the next overlay click (or return to game mode).
        nest_set_keyboard_focus(instance, &target_id);
    } else {
        instance
            .pressed_mouse_buttons
            .retain(|(b, _)| *b != button);
        instance.last_mouse_down_pane_id = instance
            .pressed_mouse_buttons
            .last()
            .map(|(_, id)| id.clone());
        instance.is_mouse_down = !instance.pressed_mouse_buttons.is_empty();
    }
    let pointer_plan = instance.panes.get(&target_id).map(|pane| {
        let (px, py, pw, ph) = nest_pane_hit_rect(instance, pane, scale_factor);
        let translated = Point2D::new(instance.last_mouse_pos.x - px, instance.last_mouse_pos.y - py);
        let evdev = winit_mouse_button_evdev(button);
        let (wx, wy) = nest_pointer_coords(instance, pane, instance.last_mouse_pos, scale_factor);
        (
            pane.external_wayland_input.clone(),
            pane.external_wayland_server.clone(),
            pane.is_remote,
            pane.remote_input_fd,
            pane.id.clone(),
            translated,
            pw,
            ph,
            evdev,
            wx,
            wy,
        )
    });
    let Some((
        ext_input,
        wayland,
        is_remote,
        remote_fd,
        pane_id,
        mut translated,
        pw,
        ph,
        evdev,
        wx,
        wy,
    )) = pointer_plan
    else {
        return;
    };
    if ext_input.is_some() || wayland.is_some() {
        if is_pressed {
            if !instance
                .pressed_external_buttons
                .iter()
                .any(|(id, b)| id == &pane_id && *b == evdev)
            {
                instance.pressed_external_buttons.push((pane_id.clone(), evdev));
            }
        } else {
            instance
                .pressed_external_buttons
                .retain(|(id, b)| !(id == &pane_id && *b == evdev));
        }
        if let Some(input) = ext_input {
            input.send_pointer_button_to_pane(&pane_id, wx, wy, evdev, is_pressed);
        } else if let Some(ws) = wayland {
            ws.lock()
                .send_pointer_button_to_pane(&pane_id, wx, wy, evdev, is_pressed);
        }
        if !is_pressed
            && instance.pressed_external_buttons.is_empty()
            && instance.active_touches.is_empty()
        {
            nest_route_cursor_moved(
                instance,
                event_loop,
                uuid,
                instance.last_mouse_pos,
                scale_factor,
            );
        }
        return;
    }
    let action = if is_pressed {
        MouseButtonAction::Down
    } else {
        MouseButtonAction::Up
    };
    let servo_button = match button {
        winit::event::MouseButton::Left => ServoMouseButton::Primary,
        winit::event::MouseButton::Right => ServoMouseButton::Secondary,
        winit::event::MouseButton::Middle => ServoMouseButton::Auxiliary,
        winit::event::MouseButton::Back => ServoMouseButton::Back,
        winit::event::MouseButton::Forward => ServoMouseButton::Forward,
        winit::event::MouseButton::Other(v) => ServoMouseButton::Other(v),
    };
    if is_remote {
        if let Some(fd) = remote_fd {
            let kind = if is_pressed { "MouseDown" } else { "MouseUp" };
            let btn_num = match servo_button {
                ServoMouseButton::Primary => 0,
                ServoMouseButton::Auxiliary => 1,
                ServoMouseButton::Secondary => 2,
                _ => 0,
            };
            let surface_id = format!("{}:{}", uuid, pane_id);
            let msg = serde_json::json!({
                "type": "Input",
                "event": {
                    "kind": kind,
                    "surface_id": surface_id,
                    "generation": 1,
                    "button": btn_num,
                    "x": translated.x,
                    "y": translated.y,
                    "modifiers": instance.modifiers.bits(),
                }
            })
            .to_string();
            forward_remote_input(fd, &msg);
        }
    } else if let Some(pane) = instance.panes.get_mut(&target_id) {
        pane.webview.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
            action,
            servo_button,
            servo::WebViewPoint::Device(translated),
        )));
    }
}

/// Whether a pane should receive mouse hit-testing.
/// Crash-covered remotes never get input (chrome overlay owns the slot). Host recovery
/// chrome (`__lotus_crash_*`) is hittable as soon as `pending_visible` is set — do not
/// wait for a layout-commit flip of `is_visible` or clicks fall through to the dead remote.
pub(super) fn pane_accepts_pointer_input(pane: &PaneInstance) -> bool {
    if pane.under_crash_cover {
        return false;
    }
    if pane.pointer_passthrough {
        return false;
    }
    if pane.pending_visible {
        return true;
    }
    // Hide in flight: still committed visible but pending_visible already false.
    if pane.is_visible {
        return false;
    }
    false
}

/// True floating overlays beat gutters. Tree-backed leaves (including sandboxed
/// remotes with `Anchor::None`) must **not** — they are layout participants, not modals.
pub(super) fn is_gutter_blocking_overlay(instance: &WindowInstance, pane: &PaneInstance) -> bool {
    if !pane_accepts_pointer_input(pane) || pane.anchor != PaneAnchor::None {
        return false;
    }
    if pane.id.starts_with("__lotus_crash_") {
        return true; // crash chrome must beat gutters for Respawn clicks
    }
    // Participating layout-tree leaf (dock or split) → allow gutters through.
    if instance.layout_root.child_participating(&pane.id) {
        return false;
    }
    true
}

/// Scrollbar beats gutter only for pixels that are in the trailing scrollbar band
/// **and outside** the gutter strip (gutter strip already biased into the far neighbor).
pub(super) fn point_in_trailing_scrollbar(
    instance: &WindowInstance,
    gutter: &crate::layout::HitTestGutter,
    point: Point2D<f32, DevicePixel>,
    scale_factor: f32,
) -> bool {
    if !instance.scrollbar_config.enabled {
        return false;
    }
    // Remotes use in-page scroll; host overlay scrollbars are in-process only.
    let neighbor_id = if gutter.left_id == DOCK_INNER_ID {
        return false;
    } else {
        gutter.left_id.as_str()
    };
    let Some(pane) = instance.panes.get(neighbor_id) else {
        return false;
    };
    if !pane.is_visible || pane.is_remote {
        return false;
    }
    let sb = (instance.scrollbar_config.width as f32 * scale_factor)
        .round()
        .max(1.0);
    let (px, py, pw, ph) = pane.input_physical_rect(scale_factor);
    let in_scrollbar = match gutter.axis {
        Axis::Horizontal => {
            let x0 = px + pw - sb;
            point.x >= x0 && point.x < px + pw && point.y >= py && point.y <= py + ph
        }
        Axis::Vertical => {
            let y0 = py + ph - sb;
            point.y >= y0 && point.y < py + ph && point.x >= px && point.x <= px + pw
        }
    };
    if !in_scrollbar {
        return false;
    }
    // Inside the gutter strip itself → gutter wins (strip is the interactive target).
    let gx = gutter.rect.origin.x as f32;
    let gy = gutter.rect.origin.y as f32;
    let gw = gutter.rect.size.width as f32;
    let gh = gutter.rect.size.height as f32;
    let in_gutter =
        point.x >= gx && point.x < gx + gw && point.y >= gy && point.y < gy + gh;
    !in_gutter
}

pub(super) fn send_pane_mouse_leave(window_id: &str, pane: &PaneInstance) {
    if pane.is_remote {
        if let Some(fd) = pane.remote_input_fd {
            let surface_id = format!("{}:{}", window_id, pane.id);
            let msg = format!(
                "{{\"type\":\"Input\",\"event\":{{\"kind\":\"MouseMove\",\"surface_id\":\"{}\",\"generation\":1,\"x\":-1,\"y\":-1,\"modifiers\":0}}}}",
                surface_id
            );
            forward_remote_input(fd, &msg);
        }
        return;
    }
    pane.webview.notify_input_event(InputEvent::MouseLeftViewport(
        MouseLeftViewportEvent {
            focus_moving_to_another_iframe: false,
        },
    ));
}

pub(super) fn clear_gutter_hover_state(instance: &mut WindowInstance) {
    if instance.gutter_hover.take().is_some() {
        // Same sticky-cursor trap as overlay resize: host Col/RowResize must be
        // dropped so the next pane hit can re-apply the nested client cursor.
        #[cfg(target_os = "linux")]
        {
            instance.nested_cursor_applied = false;
        }
        instance.window.set_cursor(winit::window::CursorIcon::Default);
    }
}

pub(super) fn enter_gutter_hover(
    instance: &mut WindowInstance,
    window_id: &str,
    left_id: &str,
    right_id: &str,
) {
    let key = (left_id.to_string(), right_id.to_string());
    if instance.gutter_hover.as_ref() == Some(&key) {
        return;
    }
    // Synthetic leave so CSS/Servo hover does not stick under the strip.
    if let Some(pid) = instance.hover_pane_id.take() {
        if let Some(pane) = instance.panes.get(&pid) {
            send_pane_mouse_leave(window_id, pane);
        }
    }
    #[cfg(target_os = "linux")]
    {
        instance.nested_cursor_applied = false;
    }
    instance.gutter_hover = Some(key);
}

/// Read the window's current monitor refresh rate in millihertz (fallback 60 Hz).
/// `NestConfig.refreshHz` overrides when set.
pub(super) fn monitor_refresh_rate_millihertz(window: &winit::window::Window) -> u32 {
    if let Some(hz) = crate::nest_config::get().refresh_hz {
        if hz > 0 {
            return hz.saturating_mul(1000);
        }
    }
    window
        .current_monitor()
        .and_then(|m| m.refresh_rate_millihertz())
        .filter(|&mhz| mhz > 0)
        .unwrap_or(60_000)
}

#[cfg(target_os = "linux")]
pub(super) fn x11_root_size(display: &str) -> Option<(u32, u32)> {
    let out = std::process::Command::new("xwininfo")
        .args(["-display", display, "-root"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let mut w = None;
    let mut h = None;
    for line in s.lines() {
        if let Some(rest) = line.trim().strip_prefix("Width:") {
            w = rest.trim().parse().ok();
        } else if let Some(rest) = line.trim().strip_prefix("Height:") {
            h = rest.trim().parse().ok();
        }
    }
    match (w, h) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
        _ => None,
    }
}

/// eglSwapInterval on the current EGL display.
/// Gamescope fifo present deadlocks with interval=1 — use 0 there and phase-align in software.
#[cfg(target_os = "linux")]
pub(crate) fn nest_set_egl_swap_interval_pub(interval: i32) {
    nest_set_egl_swap_interval(interval);
}

#[cfg(target_os = "linux")]
pub(super) fn nest_set_egl_swap_interval(interval: i32) {
    use std::os::raw::{c_int, c_void};
    // Mesa eglSwapInterval does Wayland/X11 round-trips — only call on change.
    if crate::present_feedback::cached_swap_interval() == Some(interval) {
        return;
    }
    unsafe extern "C" {
        fn eglGetCurrentDisplay() -> *mut c_void;
        fn eglSwapInterval(dpy: *mut c_void, interval: c_int) -> u32;
    }
    unsafe {
        let dpy = eglGetCurrentDisplay();
        if dpy.is_null() {
            nest_host_diag("eglSwapInterval: no current EGL display");
            return;
        }
        let ok = eglSwapInterval(dpy, interval as c_int);
        if ok != 0 {
            crate::present_feedback::set_cached_swap_interval(interval);
        }
        if crate::nest_config::get().pacing_diag {
            nest_host_diag(&format!("eglSwapInterval({interval}) ok={ok}"));
        }
    }
}

/// Append a line to the atrium host log (always on — not gated by RUST_LOG).
#[cfg(target_os = "linux")]
pub(crate) fn nest_host_diag_pub(msg: &str) {
    nest_host_diag(msg);
}

#[cfg(target_os = "linux")]
pub(super) fn nest_host_diag(msg: &str) {
    use std::io::Write;
    let line = format!(
        "[lotus-nest] {}\n",
        msg
    );
    // Mirror to tracing + durable log Steam/Game Mode can collect.
    info!("{}", line.trim_end());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/lotus-nest-host.log")
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// True when running under Bazzite/SteamOS Game Mode (embedded gamescope).
#[cfg(target_os = "linux")]
pub(crate) fn is_gamescope_session_pub() -> bool {
    is_gamescope_session()
}

/// True when Atrium should own ScreenCast (Gamescope-as-session / Game Mode).
/// False under GNOME/KDE/etc so their XDP chooser stays in charge.
#[cfg(target_os = "linux")]
pub(crate) fn should_own_screencast_pub() -> bool {
    should_own_screencast()
}

#[cfg(target_os = "linux")]
pub(super) fn is_gamescope_session() -> bool {
    if let Some(forced) = crate::nest_config::get().game_mode {
        return forced;
    }
    if std::env::var_os("GAMESCOPE_WAYLAND_DISPLAY").is_some() {
        return true;
    }
    std::env::var("XDG_CURRENT_DESKTOP")
        .map(|d| d.to_ascii_lowercase().contains("gamescope"))
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
pub(super) fn should_own_screencast() -> bool {
    let mode = crate::nest_config::get().screencast_mode;
    match mode.to_ascii_lowercase().as_str() {
        "own" | "1" | "true" | "yes" => return true,
        "host" | "0" | "false" | "no" => return false,
        _ => {}
    }
    let desk = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if desk.contains("gamescope") {
        return true;
    }
    // Nested under a real desktop DE → do not claim ScreenCast.
    const DESKTOP_DE: &[&str] = &[
        "gnome", "kde", "plasma", "hypr", "sway", "cosmic", "unity", "xfce", "mate",
        "cinnamon", "lxqt", "niri",
    ];
    if DESKTOP_DE.iter().any(|d| desk.contains(d)) {
        return false;
    }
    false
}

#[cfg(target_os = "linux")]
pub(super) fn steam_app_id_for_gamescope() -> String {
    std::env::var("SteamAppId")
        .or_else(|_| std::env::var("SteamGameId"))
        .or_else(|_| std::env::var("STEAM_COMPAT_APP_ID"))
        .unwrap_or_else(|_| "1".into())
}

/// X11 display Steam/gamescope focused for this game launch.
#[cfg(target_os = "linux")]
pub(super) fn gamescope_x11_display() -> String {
    std::env::var("STEAM_GAME_DISPLAY_0")
        .or_else(|_| std::env::var("DISPLAY"))
        .unwrap_or_else(|_| ":0".into())
}

#[cfg(target_os = "linux")]
pub(super) fn x11_window_xid(window: &winit::window::Window) -> Option<u64> {
    use raw_window_handle::RawWindowHandle;
    match window.window_handle().ok().map(|h| h.as_raw()) {
        Some(RawWindowHandle::Xlib(h)) => Some(h.window as u64),
        Some(RawWindowHandle::Xcb(h)) => Some(h.window.get() as u64),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
pub(super) fn run_xprop(args: &[&str]) -> bool {
    match std::process::Command::new("xprop").args(args).status() {
        Ok(st) if st.success() => true,
        Ok(st) => {
            warn!("[lotus-nest] xprop {:?} exited {}", args, st);
            false
        }
        Err(e) => {
            warn!("[lotus-nest] xprop {:?} failed: {}", args, e);
            false
        }
    }
}

/// Make the lotus host window look like a Steam-launched game to embedded gamescope.
/// Without these atoms Game Mode sits on a black/empty frame waiting forever.
/// Mirrors ChimeraOS `gamescope-fg`: STEAM_GAME on the window + BASELAYER focus on root.
#[cfg(target_os = "linux")]
pub(super) fn tag_window_for_gamescope(window: &winit::window::Window) {
    if !is_gamescope_session() {
        return;
    }
    let Some(xid) = x11_window_xid(window) else {
        warn!(
            "[lotus-nest] Game Mode: host window is not X11 — cannot set STEAM_GAME \
             (WINIT_UNIX_BACKEND=x11 required; bin/atrium sets this)"
        );
        return;
    };

    let app_id = steam_app_id_for_gamescope();
    let display = gamescope_x11_display();
    let id_arg = format!("0x{:x}", xid);

    // Nested compositor model (like nested gamescope): atrium's host window IS the
    // Steam game surface on STEAM_GAME_DISPLAY_0. Inner game+HUD live in our smithay
    // panes — we are NOT STEAM_OVERLAY / GAMESCOPE_EXTERNAL_OVERLAY (mangoapp).
    let steam_ok = run_xprop(&[
        "-display",
        &display,
        "-id",
        &id_arg,
        "-f",
        "STEAM_GAME",
        "32c",
        "-set",
        "STEAM_GAME",
        &app_id,
    ]);

    // Force fully opaque — transparent hosts often composite as "nothing" in gamescope.
    let _ = run_xprop(&[
        "-display",
        &display,
        "-id",
        &id_arg,
        "-f",
        "_NET_WM_WINDOW_OPACITY",
        "32c",
        "-set",
        "_NET_WM_WINDOW_OPACITY",
        "4294967295",
    ]);

    // steamcompmgr prefers a fullscreen game window; logs showed _NET_WM_STATE missing.
    let _ = run_xprop(&[
        "-display",
        &display,
        "-id",
        &id_arg,
        "-f",
        "_NET_WM_STATE",
        "32a",
        "-set",
        "_NET_WM_STATE",
        "_NET_WM_STATE_FULLSCREEN",
    ]);

    // Only our appid. Merging Steam's list lets 413091/769 float first and we
    // never win pick_primary_focus even after we have commits.
    let baselayer = app_id.clone();

    let focus_ok = run_xprop(&[
        "-display",
        &display,
        "-root",
        "-format",
        "GAMESCOPECTRL_BASELAYER_APPID",
        "32co",
        "-set",
        "GAMESCOPECTRL_BASELAYER_APPID",
        &baselayer,
    ]);

    // Do NOT pin GAMESCOPECTRL_BASELAYER_WINDOW until steamcompmgr has commits for
    // us. steamcompmgr.cpp: pick selects the WINDOW first, then only sets
    // focusWindow if window_has_commits(); otherwise FOCUSED_APP stays on Steam (769)
    // and input never reaches atrium (F9/Discord invisible).

    // Also nudge the UI display root (:0) — steamcompmgr often reads focus there.
    if display != ":0" {
        let _ = run_xprop(&[
            "-display",
            ":0",
            "-root",
            "-format",
            "GAMESCOPECTRL_BASELAYER_APPID",
            "32co",
            "-set",
            "GAMESCOPECTRL_BASELAYER_APPID",
            &baselayer,
        ]);
        let _ = run_xprop(&[
            "-display",
            ":0",
            "-root",
            "-remove",
            "GAMESCOPECTRL_BASELAYER_WINDOW",
        ]);
    }
    let _ = run_xprop(&[
        "-display",
        &display,
        "-root",
        "-remove",
        "GAMESCOPECTRL_BASELAYER_WINDOW",
    ]);

    if steam_ok {
        info!(
            "[lotus-nest] Game Mode: STEAM_GAME={} on {} (display {}), baselayer focus={}",
            app_id, id_arg, display, focus_ok
        );
    }

    // Retry a few times — window may not be mapped on the first ShowWindow tick.
    let retry_display = display.clone();
    let retry_id = id_arg.clone();
    let retry_app = app_id.clone();
    let retry_baselayer = baselayer.clone();
    let _ = std::thread::Builder::new()
        .name("lotus-gamescope-tag".into())
        .spawn(move || {
            for i in 1..=8 {
                std::thread::sleep(std::time::Duration::from_millis(150 * i as u64));
                let _ = run_xprop(&[
                    "-display",
                    &retry_display,
                    "-id",
                    &retry_id,
                    "-f",
                    "STEAM_GAME",
                    "32c",
                    "-set",
                    "STEAM_GAME",
                    &retry_app,
                ]);
                let _ = run_xprop(&[
                    "-display",
                    &retry_display,
                    "-root",
                    "-format",
                    "GAMESCOPECTRL_BASELAYER_APPID",
                    "32co",
                    "-set",
                    "GAMESCOPECTRL_BASELAYER_APPID",
                    &retry_baselayer,
                ]);
                if retry_display != ":0" {
                    let _ = run_xprop(&[
                        "-display",
                        ":0",
                        "-root",
                        "-format",
                        "GAMESCOPECTRL_BASELAYER_APPID",
                        "32co",
                        "-set",
                        "GAMESCOPECTRL_BASELAYER_APPID",
                        &retry_baselayer,
                    ]);
                }
            }
        });
}

/// Coalesce gamescope present kicks — a flood of RedrawWindow+Wake into winit's
/// user-event drain livelocks with spin_event_loop → NewFrameReady → more events,
/// so RedrawRequested never runs (stuck on black present #1).
#[cfg(target_os = "linux")]
pub(crate) static GAMESCOPE_CADENCE_PENDING: AtomicBool = AtomicBool::new(false);

/// Coalesce nested DMA-BUF/SHM commit wakes — one in-flight RedrawWindow drains
/// pump_frames; commit spam must not flood the user-event queue.
#[cfg(target_os = "linux")]
pub(crate) static NESTED_REDRAW_PENDING: AtomicBool = AtomicBool::new(false);
/// Bumped on every nested buffer import (coalesce + mid-present follow-up).
#[cfg(target_os = "linux")]
pub(crate) static NESTED_REDRAW_GEN: AtomicU64 = AtomicU64::new(0);
/// After present: allow the next commit wake; if a newer buffer arrived mid-frame,
/// queue one immediate follow-up (game-driven coalesce, not a refresh timer).
#[cfg(target_os = "linux")]
pub(super) fn nest_finish_nested_redraw(instance: &WindowInstance, gen_at_start: u64) {
    let newer = NESTED_REDRAW_GEN.load(Ordering::SeqCst) != gen_at_start;
    NESTED_REDRAW_PENDING.store(false, Ordering::SeqCst);
    if !newer {
        return;
    }
    if !NESTED_REDRAW_PENDING.swap(true, Ordering::SeqCst) {
        instance.window.request_redraw();
    }
}

/// Kick one RedrawWindow per refresh period so gamescope X11 keeps scanning us out.
#[cfg(target_os = "linux")]
pub(super) fn start_gamescope_present_cadence(window_id: String, refresh_mhz: u32) {
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, AtomicOrdering::SeqCst) {
        return;
    }
    let period_ms = (1_000_000u64 / refresh_mhz.max(1) as u64).max(1);
    let _ = std::thread::Builder::new()
        .name("lotus-gs-cadence".into())
        .spawn(move || {
            nest_host_diag(&format!(
                "gamescope present cadence thread start period={}ms window={}",
                period_ms, window_id
            ));
            loop {
                std::thread::sleep(std::time::Duration::from_millis(period_ms));
                // VRR / game-driven: never kick while primary commits are fresh —
                // free-running at panel max defeats adaptive-sync passthrough.
                // Fixed SoftFifo: keep kicking so spare vblanks hold the last frame
                // (mailbox rewind when the game sits well below refresh).
                let game_fresh = crate::pacing::game_commit_fresh(std::time::Duration::from_millis(
                    crate::pacing::PACING_IDLE_MS,
                ));
                if game_fresh && !crate::pacing::cadence_fills_spare_vblanks() {
                    continue;
                }
                // One in-flight kick only — send_event already wakes the X11 loop.
                if GAMESCOPE_CADENCE_PENDING.swap(true, AtomicOrdering::SeqCst) {
                    continue;
                }
                let Some(proxy) = EVENT_LOOP_PROXY.get() else {
                    GAMESCOPE_CADENCE_PENDING.store(false, AtomicOrdering::SeqCst);
                    continue;
                };
                if proxy
                    .send_event(EngineCommand::RedrawWindow(window_id.clone()))
                    .is_err()
                {
                    GAMESCOPE_CADENCE_PENDING.store(false, AtomicOrdering::SeqCst);
                }
            }
        });
}

/// Nested atrium Xwayland is not gamescope. Gamescope WSI (VkLayer_FROG_gamescope_wsi)
/// keys off GAMESCOPE_WAYLAND_DISPLAY and will try to resolve our :N as a gamescope
/// xwayland server id — that fails / stalls (XIO on nested :2). Strip outer session
/// hints the way nested gamescope isolates its own children from a parent compositor.
///
/// `restore_steam_overlay`: only for the primary game pane. Host LD_PRELOAD has
/// gameoverlayrenderer stripped (bin/atrium); Proton needs ATRIUM_SAVED_LD_PRELOAD.
/// Never restore overlay onto Discord or other overlay panes.
#[cfg(target_os = "linux")]
/// Gamescope often ships `LANG=C` / no session bus. Terminal TUIs need UTF-8
/// (discordo QR block chars) and the user bus for libsecret / oo7 keyring tokens.
pub(super) fn nest_apply_session_env(cmd: &mut std::process::Command) {
    let utf8 = std::env::var("LANG")
        .ok()
        .filter(|l| {
            let u = l.to_ascii_uppercase();
            u.contains("UTF-8") || u.contains("UTF8")
        })
        .unwrap_or_else(|| "C.UTF-8".into());
    cmd.env("LANG", &utf8);
    cmd.env("LC_CTYPE", &utf8);
    cmd.env("LC_MESSAGES", &utf8);
    // LC_ALL=C from gamescope would override the UTF-8 LANG above.
    match std::env::var("LC_ALL") {
        Ok(v) => {
            let u = v.to_ascii_uppercase();
            if v.is_empty() || v == "C" || v == "POSIX" || !(u.contains("UTF-8") || u.contains("UTF8"))
            {
                cmd.env_remove("LC_ALL");
            }
        }
        Err(_) => {}
    }
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") {
        let bus_path = std::path::Path::new(&runtime).join("bus");
        if bus_path.exists() {
            cmd.env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", bus_path.display()),
            );
        }
    }
    // Only when we own ScreenCast: nest clients must see the gamescope desktop
    // so their getDisplayMedia hits the same XDP routing as the host.
    if should_own_screencast() {
        if let Ok(desk) = std::env::var("XDG_CURRENT_DESKTOP") {
            cmd.env("XDG_CURRENT_DESKTOP", desk);
        } else {
            cmd.env("XDG_CURRENT_DESKTOP", "gamescope");
        }
        cmd.env("ATRIUM_OWN_SCREENCAST", "1");
        // Host forces XDG_SESSION_TYPE=x11 for winit tagging; Chromium's
        // WebRTCPipeWireCapturer keys off session type + WAYLAND_DISPLAY and
        // otherwise falls back to X11 DesktopCapturer (which fails in the nest).
        cmd.env("XDG_SESSION_TYPE", "wayland");
    }
}

pub(super) fn extract_flatpak_app_id(args: &[String]) -> Option<&str> {
    let run_pos = args.iter().position(|a| a == "run")?;
    for arg in &args[run_pos + 1..] {
        if !arg.starts_with('-') && !arg.is_empty() {
            return Some(arg.as_str());
        }
    }
    None
}

pub(super) fn is_discord_rpc_flatpak_app(app_id: &str) -> bool {
    matches!(app_id, "com.discordapp.Discord" | "dev.vencord.Vesktop")
}

pub(super) fn should_bridge_flatpak_rpc(app_id: &str, host_link: &std::path::Path) -> bool {
    if is_discord_rpc_flatpak_app(app_id) {
        return true;
    }
    if let Ok(target) = std::fs::read_link(host_link) {
        let s = target.to_string_lossy();
        let app_suffix = format!("/app/{}/discord-ipc-0", app_id);
        return s.ends_with(&app_suffix)
            || (s.contains("/lotus-nest-") && s.ends_with("/discord-ipc-0"));
    }
    false
}

/// Bridge a Flatpak child's isolated `discord-ipc-0` socket into the host's
/// `$XDG_RUNTIME_DIR/discord-ipc-0` without clobbering a real non-symlink host socket.
pub(super) fn bridge_flatpak_discord_ipc(
    app_id: &str,
    host_runtime: &std::path::Path,
    isolated_runtime: &std::path::Path,
) {
    if host_runtime == isolated_runtime {
        return;
    }
    let host_link = host_runtime.join("discord-ipc-0");
    if !should_bridge_flatpak_rpc(app_id, &host_link) {
        return;
    }

    let isolated_sock = isolated_runtime.join("discord-ipc-0");
    // Remove any leftover socket in our private runtime dir so the newly spawned
    // client always binds slot 0 instead of falling back to discord-ipc-1.
    let _ = std::fs::remove_file(&isolated_sock);

    match std::fs::symlink_metadata(&host_link) {
        Ok(meta) if !meta.file_type().is_symlink() => {
            warn!(
                "[lotus-nest] skipping flatpak rpc bridge: {} exists and is not a symlink",
                host_link.display()
            );
            return;
        }
        Ok(_) => {
            let _ = std::fs::remove_file(&host_link);
        }
        Err(_) => {}
    }

    #[cfg(unix)]
    match std::os::unix::fs::symlink(&isolated_sock, &host_link) {
        Ok(()) => {
            info!(
                "[lotus-nest] flatpak rpc bridge: {} -> {}",
                host_link.display(),
                isolated_sock.display()
            );
        }
        Err(e) => {
            warn!(
                "[lotus-nest] flatpak rpc bridge failed ({} -> {}): {}",
                host_link.display(),
                isolated_sock.display(),
                e
            );
        }
    }
}

pub(super) fn sanitize_nested_gamescope_env(cmd: &mut std::process::Command, restore_steam_overlay: bool) {
    cmd.env("ENABLE_GAMESCOPE_WSI", "0");
    cmd.env("DISABLE_GAMESCOPE_WSI", "1");
    cmd.env_remove("GAMESCOPE_WAYLAND_DISPLAY");
    // Children talk to atrium's nested Xwayland, not Steam's game display.
    // gamescope main.cpp: STEAM_GAME_DISPLAY_0 is the *outer* game xwayland (:1).
    cmd.env_remove("STEAM_GAME_DISPLAY_0");
    cmd.env_remove("STEAM_GAME_DISPLAY_1");
    // Drop Gamescope-only WSI/Xwayland hints that break atrium's nested X11.
    cmd.env_remove("vk_xwayland_wait_ready");
    cmd.env_remove("vk_khr_present_wait");
    cmd.env_remove("ENABLE_HDR_WSI");
    cmd.env_remove("GAMESCOPE_LIMITER_FILE");
    cmd.env_remove("LIBEI_SOCKET");
    nest_apply_session_env(cmd);

    if restore_steam_overlay {
        match crate::nest_config::get().saved_ld_preload {
            Some(saved) if !saved.is_empty() => {
                cmd.env("LD_PRELOAD", &saved);
                info!(
                    "[lotus-nest] restored saved LD_PRELOAD for game child (len={})",
                    saved.len()
                );
            }
            _ => {
                cmd.env_remove("LD_PRELOAD");
            }
        }
    } else {
        // Discord / non-game: inherit host (overlay already stripped) and scrub leftovers.
        if let Ok(preload) = std::env::var("LD_PRELOAD") {
            let filtered: Vec<&str> = preload
                .split(':')
                .filter(|p| {
                    let l = p.to_ascii_lowercase();
                    !l.contains("gamescope") && !l.contains("gameoverlayrenderer")
                })
                .collect();
            if filtered.is_empty() {
                cmd.env_remove("LD_PRELOAD");
            } else if filtered.len() != preload.split(':').count() {
                cmd.env("LD_PRELOAD", filtered.join(":"));
            }
        }
    }
}

/// Unfocused (and on Wayland, typically minimized too — no reliable signal): 10 Hz.
const BACKGROUND_REFRESH_MILLIHERTZ: u32 = 10_000; // 10 Hz
/// Pause sandboxed graphics when the platform *explicitly* reports hidden
/// (X11 occlude/minimize, zero-size). Wayland does not provide this via winit today.
const HIDDEN_REFRESH_MILLIHERTZ: u32 = 0;

pub(super) fn window_is_viewable(instance: &WindowInstance) -> bool {
    #[cfg(target_os = "linux")]
    {
        return crate::pacing::window_is_viewable(instance);
    }
    #[cfg(not(target_os = "linux"))]
    {
        if instance.zero_size {
            return false;
        }
        if instance.os_minimized {
            return false;
        }
        !instance.os_occluded
    }
}

pub(super) fn effective_refresh_millihertz(instance: &WindowInstance, monitor_mhz: u32) -> u32 {
    let monitor = monitor_mhz.max(1);
    // Embedded gamescope (Bazzite Game Mode) lies about focus/occlusion for X11
    // clients — winit often sees unfocused+occluded even while steamcompmgr is
    // showing us. Pausing paints → permanent black screen with Steam's B-to-exit
    // bar, while nested audio (Discord/game) still works. Always run full rate.
    #[cfg(target_os = "linux")]
    if is_gamescope_session() {
        if instance.zero_size {
            return HIDDEN_REFRESH_MILLIHERTZ;
        }
        return monitor;
    }
    if !window_is_viewable(instance) {
        HIDDEN_REFRESH_MILLIHERTZ // 0 = engine graphics pause
    } else if instance.os_focused {
        monitor
    } else {
        BACKGROUND_REFRESH_MILLIHERTZ.min(monitor)
    }
}

pub(super) fn push_display_timing_to_remotes(instance: &WindowInstance) {
    for pane in instance.panes.values() {
        if let Some(fd) = pane.remote_input_fd {
            send_remote_display_timing(fd, instance.refresh_rate_millihertz);
        }
    }
}

pub(super) fn sync_minimized_from_os(instance: &mut WindowInstance) {
    // Wayland always returns None — leave os_minimized unchanged there.
    if let Some(minimized) = instance.window.is_minimized() {
        instance.os_minimized = minimized;
    }
}

pub(super) fn apply_refresh_policy(instance: &mut WindowInstance) {
    instance.monitor_refresh_rate_millihertz =
        monitor_refresh_rate_millihertz(&instance.window);
    let next = effective_refresh_millihertz(
        instance,
        instance.monitor_refresh_rate_millihertz,
    );
    if next != instance.refresh_rate_millihertz {
        info!(
            "Rust: refresh policy {}→{} mHz (focused={} viewable={} minimized={} occluded={} zero={})",
            instance.refresh_rate_millihertz,
            next,
            instance.os_focused,
            window_is_viewable(instance),
            instance.os_minimized,
            instance.os_occluded,
            instance.zero_size,
        );
        instance.refresh_rate_millihertz = next;
        push_display_timing_to_remotes(instance);
        #[cfg(target_os = "linux")]
        if let Some(ref ws) = instance.nested_compositor {
            ws.lock().set_output_refresh(next);
        }
    }
    #[cfg(target_os = "linux")]
    apply_pacing_policy(instance);
}

#[cfg(target_os = "linux")]
pub(super) fn apply_pacing_policy(instance: &mut WindowInstance) {
    if instance.nested_compositor.is_none() {
        return;
    }
    let resolved = crate::pacing::resolve_pacing_policy();
    if resolved == instance.pacing_policy {
        return;
    }
    let prev = instance.pacing_policy;
    instance.pacing_policy = resolved;
    instance.pacing_policy_generation = instance.pacing_policy_generation.wrapping_add(1);
    info!(
        "[lotus-pacing] policy {:?} → {:?} @ {} mHz (gen={})",
        prev,
        resolved,
        instance.refresh_rate_millihertz,
        instance.pacing_policy_generation,
    );
    if let Some(ref ws) = instance.nested_compositor {
        ws.lock().set_pacing_policy(resolved);
    }
    instance.force_scene_repaint = true;
    instance.window.request_redraw();
}

#[cfg(target_os = "linux")]
pub(super) fn send_remote_display_timing(fd: std::os::unix::io::RawFd, millihertz: u32) {
    // 0 = host-authoritative graphics pause (explicit hide only).
    let msg = format!(
        "{{\"type\":\"SetDisplayTiming\",\"refresh_rate_millihertz\":{}}}",
        millihertz
    );
    forward_remote_input(fd, &msg);
}

#[cfg(not(target_os = "linux"))]
pub(super) fn send_remote_display_timing(_fd: i32, _millihertz: u32) {}

#[cfg(target_os = "linux")]
pub(super) fn send_remote_vsync(fd: std::os::unix::io::RawFd, surface_id: &str, presentation_time_ns: u64) {
    let msg = format!(
        "{{\"type\":\"Vsync\",\"surface_id\":{},\"presentation_time_ns\":{}}}",
        serde_json::to_string(surface_id).unwrap_or_else(|_| "\"\"".into()),
        presentation_time_ns
    );
    forward_remote_input(fd, &msg);
}

#[cfg(not(target_os = "linux"))]
pub(super) fn send_remote_vsync(_fd: i32, _surface_id: &str, _presentation_time_ns: u64) {}


#[cfg(test)]
mod flatpak_rpc_tests {
    use super::{bridge_flatpak_discord_ipc, extract_flatpak_app_id};

    fn make_temp_dir(prefix: &str) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), id));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test temp dir");
        dir
    }

    #[test]
    fn extract_flatpak_app_id_skips_run_and_flags() {
        let args: Vec<String> = vec![
            "run".into(),
            "--filesystem=/tmp/lotus-nest-1-2".into(),
            "--env=XDG_RUNTIME_DIR=/tmp/lotus-nest-1-2".into(),
            "--talk-name=org.freedesktop.Notifications".into(),
            "com.discordapp.Discord".into(),
            "--multi-instance".into(),
        ];
        assert_eq!(extract_flatpak_app_id(&args), Some("com.discordapp.Discord"));

        let vesktop: Vec<String> = vec![
            "run".into(),
            "--env=TZ=America/Chicago".into(),
            "dev.vencord.Vesktop".into(),
            "--no-sandbox".into(),
        ];
        assert_eq!(extract_flatpak_app_id(&vesktop), Some("dev.vencord.Vesktop"));

        let empty: Vec<String> = vec!["info".into(), "com.discordapp.Discord".into()];
        assert_eq!(extract_flatpak_app_id(&empty), None);
    }

    #[test]
    fn bridge_flatpak_discord_ipc_retargets_symlink_and_clears_stale_isolated_sock() {
        let root = make_temp_dir("lotus-fp-rpc");
        let host_rt = root.join("host-rt");
        let iso_rt = root.join("lotus-nest-123-456");
        std::fs::create_dir_all(&host_rt).unwrap();
        std::fs::create_dir_all(&iso_rt).unwrap();

        let host_link = host_rt.join("discord-ipc-0");
        let stale_app_target = host_rt.join("app/com.discordapp.Discord/discord-ipc-0");
        std::os::unix::fs::symlink(&stale_app_target, &host_link).unwrap();

        let iso_sock = iso_rt.join("discord-ipc-0");
        std::fs::write(&iso_sock, b"stale").unwrap();

        bridge_flatpak_discord_ipc("com.discordapp.Discord", &host_rt, &iso_rt);

        assert!(!iso_sock.exists(), "stale isolated socket must be removed before spawn");
        assert_eq!(std::fs::read_link(&host_link).unwrap(), iso_sock);

        // Switching to a non-symlink real socket must NOT be overwritten.
        std::fs::remove_file(&host_link).unwrap();
        std::fs::write(&host_link, b"real-host-discord").unwrap();
        bridge_flatpak_discord_ipc("dev.vencord.Vesktop", &host_rt, &iso_rt);
        assert!(
            !std::fs::symlink_metadata(&host_link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "real non-symlink host socket must never be clobbered"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod overlay_drag_tests {
    use super::{clamp_nested_pointer_coords, resolve_overlay_drag_capture};
    use std::collections::HashMap;

    #[test]
    fn clamp_nested_pointer_coords_bounds_out_of_viewport_drags() {
        assert_eq!(clamp_nested_pointer_coords(50.0, -25.0, 480.0, 640.0), (50.0, 0.0));
        assert_eq!(clamp_nested_pointer_coords(-12.5, 900.0, 480.0, 640.0), (0.0, 639.0));
        assert_eq!(clamp_nested_pointer_coords(120.5, 240.25, 480.0, 640.0), (120.5, 240.25));
        assert_eq!(clamp_nested_pointer_coords(10.0, 10.0, 1.0, 1.0), (0.0, 0.0));
        assert_eq!(clamp_nested_pointer_coords(-5.0, 5.0, 0.0, 0.0), (0.0, 0.0));
    }

    #[test]
    fn resolve_overlay_drag_capture_prefers_mouse_then_touch_and_ignores_primary_game() {
        let mut touches = HashMap::new();
        assert_eq!(
            resolve_overlay_drag_capture(false, None, &touches, Some("game_surface")),
            None
        );

        assert_eq!(
            resolve_overlay_drag_capture(
                true,
                Some("plugin:discord-sidecar:app"),
                &touches,
                Some("game_surface")
            ),
            Some("plugin:discord-sidecar:app")
        );

        assert_eq!(
            resolve_overlay_drag_capture(
                true,
                Some("game_surface"),
                &touches,
                Some("game_surface")
            ),
            None
        );

        touches.insert(1, "plugin:discord-sidecar:app".to_string());
        assert_eq!(
            resolve_overlay_drag_capture(false, None, &touches, Some("game_surface")),
            Some("plugin:discord-sidecar:app")
        );
    }
}
