//! Frame pacing and about_to_wait render loop for LotusApp.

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
    pub(super) fn handle_about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Pad focus step once per loop turn (before spin/paint decisions).
        #[cfg(target_os = "linux")]
        self.drain_pad_input(true, Some(event_loop));

        // Servo needs to process any queued internal events before the event loop sleeps.
        // This mirrors servoshell's `pump_servo_event_loop` call structure.
        // Without this, Servo's internal work (like deferred layout/paint) doesn't get
        // picked up until an external event wakes the loop.
        if let Some(servo) = &self.servo {
            servo.spin_event_loop();
        }

        // Consolidated Redraw Request — only when something actually needs paint.
        // Do NOT force-redraw every vsync merely because remotes exist: FramePublished
        // already calls requestRedraw, and blind redraws re-emit Vsync → double-drive
        // sandboxed paint/readback. Poll SHM for unread frames so unfocused drain still works.
        //
        // VRR / game-driven: primary commits wake RedrawWindow. Do NOT run a fixed
        // present timer while the game is actively committing — that spoils adaptive sync.
        // Stall fallback (>50ms since last primary commit) or overlay mode may pace.
        let mut pending_remote_work = false;
        let mut pace_to_refresh = false;
        let mut pace_occluded = false;
        let mut pace_refresh_mhz: u32 = 60000;
        #[cfg(target_os = "linux")]
        let mut soft_fifo_wake: Option<Instant> = None;
        for window in self.windows.values_mut() {
            sync_minimized_from_os(window);
            apply_refresh_policy(window);

            let viewable = window_is_viewable(window);
            let mut any_needs_repaint = false;
            let mut reason = String::new();
            let mhz = window.refresh_rate_millihertz.max(1);
            pace_refresh_mhz = mhz;

            // Unified SoftFifo active predicate (matches atrium_host_present & RedrawRequested).
            #[cfg(target_os = "linux")]
            let soft_fifo_active = crate::pacing::soft_fifo_enforced(window);
            #[cfg(not(target_os = "linux"))]
            let soft_fifo_active = false;
            #[cfg(target_os = "linux")]
            if !soft_fifo_active {
                window.scene_ready_for_swap = false;
            }
            #[cfg(target_os = "linux")]
            if soft_fifo_active {
                let live_game_mode = window.game_mode
                    && crate::pacing::present_activity(window)
                        == crate::pacing::PresentActivity::GameActive;
                let has_present_work = window.scene_ready_for_swap
                    || crate::pacing::wants_fixed_hold_cadence(window)
                    || crate::pacing::primary_has_unpresented_frame(window)
                    || window.force_scene_repaint
                    || window.overlay_dirty
                    || window.committed_layout.is_some()
                    || window.panes.values().any(|p| {
                        let visible_or_needed =
                            !live_game_mode || p.is_remote || p.is_visible || p.pending_visible;
                        (p.needs_repaint && visible_or_needed)
                            || p.is_dirty
                            || p.frame_seq != p.last_presented_seq
                    });
                if has_present_work {
                    let until = if window.scene_ready_for_swap {
                        crate::pacing::soft_fifo_gate_instant()
                    } else {
                        crate::pacing::soft_fifo_composite_instant()
                    };
                    if let Some(until) = until {
                        soft_fifo_wake = Some(match soft_fifo_wake {
                            Some(prev) => prev.min(until),
                            None => until,
                        });
                    }
                    let due = if window.scene_ready_for_swap {
                        crate::pacing::soft_fifo_gate_due()
                    } else {
                        crate::pacing::soft_fifo_composite_due()
                    };
                    if due {
                        any_needs_repaint = true;
                        reason = if window.scene_ready_for_swap {
                            "soft_fifo swap gate".into()
                        } else {
                            "soft_fifo composite window".into()
                        };
                    }
                }
            } else if viewable && crate::pacing::wants_stall_present_timer(window) {
                // UiIdle stall / non-SoftFifo hold — safe to pace-redraw.
                pace_to_refresh = true;
                any_needs_repaint = true;
                reason = if crate::pacing::wants_fixed_hold_cadence(window) {
                    "fixed SoftFifo hold cadence".into()
                } else {
                    "atrium stall/overlay present fallback".into()
                };
            }
            // Guard A: keep a slow FrameDone while the host is hidden so Proton
            // does not deadlock, without calling eglSwapInterval(1).
            #[cfg(target_os = "linux")]
            if !viewable && window.nested_compositor.is_some() {
                pace_occluded = true;
                let due = window
                    .last_occluded_frame_done
                    .map(|t| t.elapsed() >= Duration::from_millis(150))
                    .unwrap_or(true);
                if due {
                    any_needs_repaint = true;
                    reason = "occluded nested FrameDone".into();
                }
            }

            for pane in window.panes.values() {
                // HUD/Servo: game input + GameActive (or SoftFifo gate) → defer to next gate/game present.
                // Ignore completely hidden Servo panes during live GameActive so background DOM work
                // never marks the overlay dirty or wakes unnecessary compositing.
                if pane.needs_repaint && viewable {
                    #[cfg(target_os = "linux")]
                    if window.game_mode
                        && !pane.is_remote
                        && !pane.is_visible
                        && !pane.pending_visible
                        && crate::pacing::present_activity(window)
                            == crate::pacing::PresentActivity::GameActive
                    {
                        continue;
                    }
                    #[cfg(target_os = "linux")]
                    if soft_fifo_active || crate::pacing::defer_overlay_servo_wake(window) {
                        window.overlay_dirty = true;
                        continue;
                    }
                    any_needs_repaint = true;
                    reason = format!("Pane '{}' needs repaint", pane.id);
                }
            }
            #[cfg(target_os = "linux")]
            if window.force_scene_repaint && viewable {
                // Host upscale / mode changes piggyback on SoftFifo gate — never
                // free-run presents between deadlines (mailbox hitch rewind).
                if soft_fifo_active {
                    if crate::pacing::soft_fifo_gate_due() {
                        any_needs_repaint = true;
                        reason = "force_scene_repaint (soft_fifo gate)".into();
                    }
                } else {
                    any_needs_repaint = true;
                    reason = "force_scene_repaint".into();
                }
            } else if window.overlay_dirty && viewable {
                // Under SoftFifo+GameActive, piggyback on the gate — do not let
                // overlay_dirty free-run presents at panel Hz (60→120 regression).
                if soft_fifo_active {
                    if crate::pacing::soft_fifo_gate_due() {
                        any_needs_repaint = true;
                        reason = "overlay dirty (soft_fifo gate)".into();
                    }
                } else if !window.game_mode
                    || crate::pacing::present_activity(window)
                        == crate::pacing::PresentActivity::UiIdle
                {
                    any_needs_repaint = true;
                    reason = if window.game_mode {
                        "overlay dirty (UiIdle)".into()
                    } else {
                        "overlay dirty (overlay mode)".into()
                    };
                }
            }
            if any_needs_repaint {
                trace!("Rust: [Lifecycle] Requesting Redraw for window (Reason: {})", reason);
                window.window.request_redraw();
            }
        }

        #[cfg(target_os = "linux")]
        if let Some(until) = soft_fifo_wake {
            // Prefer SoftFifo gate over generic refresh WaitUntil — same cadence,
            // but aligned to the PLL deadline and non-blocking for DeviceEvents.
            event_loop.set_control_flow(ControlFlow::WaitUntil(until));
        } else if pace_occluded {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(150),
            ));
        } else if pace_to_refresh || pending_remote_work {
            let period =
                Duration::from_nanos(1_000_000_000_000u64 / pace_refresh_mhz.max(1) as u64);
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + period));
        } else {
            // Game-driven or idle: sleep until commit / input wakes us.
            event_loop.set_control_flow(ControlFlow::Wait);
        }
        #[cfg(not(target_os = "linux"))]
        if pace_occluded {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(150),
            ));
        } else if pace_to_refresh || pending_remote_work {
            let period =
                Duration::from_nanos(1_000_000_000_000u64 / pace_refresh_mhz.max(1) as u64);
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + period));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

}
