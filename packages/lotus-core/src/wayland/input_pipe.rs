//! Lock-free relative mouse accumulator, sub-pixel wl_fixed carry, and command handle.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use crossbeam_channel::Sender;
use smithay::reexports::calloop::ping::Ping;

use super::WaylandCommand;

const Q16_SCALE: f64 = 65536.0;
const WL_FIXED_SCALE: f64 = 256.0;

static SENS_BITS: AtomicU64 = AtomicU64::new(0);
static SENS_INIT: OnceLock<()> = OnceLock::new();

/// User sensitivity multiplier (`ATRIUM_MOUSE_SENSITIVITY`), strictly 1.0 by default.
pub fn mouse_sensitivity() -> f64 {
    SENS_INIT.get_or_init(|| {
        let initial = std::env::var("ATRIUM_MOUSE_SENSITIVITY")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(1.0);
        let _ = SENS_BITS.compare_exchange(
            0,
            initial.to_bits(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    });
    let bits = SENS_BITS.load(Ordering::Acquire);
    let val = f64::from_bits(bits);
    if val.is_finite() && val > 0.0 {
        val
    } else {
        1.0
    }
}

pub fn set_mouse_sensitivity(sens: f64) {
    let clamped = if sens.is_finite() && sens > 0.0 {
        sens.clamp(0.1, 5.0)
    } else {
        1.0
    };
    let _ = mouse_sensitivity();
    SENS_BITS.store(clamped.to_bits(), Ordering::Release);
}

/// Optional A/B mode (`ATRIUM_INPUT_LATCH_ONLY=1`): hold relative deltas until FrameDone.
pub fn input_latch_only_vsync() -> bool {
    static LATCH: OnceLock<bool> = OnceLock::new();
    *LATCH.get_or_init(|| {
        matches!(
            std::env::var("ATRIUM_INPUT_LATCH_ONLY").as_deref(),
            Ok("1") | Ok("true")
        )
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AccumulatedDelta {
    pub dx: f64,
    pub dy: f64,
    pub last_input_ns: u64,
    pub samples: u64,
}

/// Wait-free fixed-point accumulator shared across input producers and the Wayland thread.
pub struct SharedRelativeAccumulator {
    dx_q16: AtomicI64,
    dy_q16: AtomicI64,
    last_input_ns: AtomicU64,
    sample_count: AtomicU64,
    evdev_mouse_active: AtomicBool,
    latch_only_vsync: AtomicBool,
}

impl Default for SharedRelativeAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedRelativeAccumulator {
    pub fn new() -> Self {
        Self {
            dx_q16: AtomicI64::new(0),
            dy_q16: AtomicI64::new(0),
            last_input_ns: AtomicU64::new(0),
            sample_count: AtomicU64::new(0),
            evdev_mouse_active: AtomicBool::new(false),
            latch_only_vsync: AtomicBool::new(input_latch_only_vsync()),
        }
    }

    pub fn push_delta(&self, dx: f64, dy: f64, now_ns: u64) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let qx = (dx * Q16_SCALE).round() as i64;
        let qy = (dy * Q16_SCALE).round() as i64;
        if qx == 0 && qy == 0 {
            return;
        }
        self.last_input_ns.store(now_ns, Ordering::Release);
        if qx != 0 {
            self.dx_q16.fetch_add(qx, Ordering::AcqRel);
        }
        if qy != 0 {
            self.dy_q16.fetch_add(qy, Ordering::AcqRel);
        }
        self.sample_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn drain(&self) -> Option<AccumulatedDelta> {
        let raw_x = self.dx_q16.swap(0, Ordering::AcqRel);
        let raw_y = self.dy_q16.swap(0, Ordering::AcqRel);
        if raw_x == 0 && raw_y == 0 {
            return None;
        }
        let samples = self.sample_count.swap(0, Ordering::Relaxed);
        let last_input_ns = self.last_input_ns.load(Ordering::Acquire);
        Some(AccumulatedDelta {
            dx: raw_x as f64 / Q16_SCALE,
            dy: raw_y as f64 / Q16_SCALE,
            last_input_ns,
            samples,
        })
    }

    pub fn clear(&self) {
        self.dx_q16.store(0, Ordering::Release);
        self.dy_q16.store(0, Ordering::Release);
        self.sample_count.store(0, Ordering::Relaxed);
    }

    pub fn set_evdev_mouse_active(&self, active: bool) {
        self.evdev_mouse_active.store(active, Ordering::Release);
    }

    pub fn is_evdev_mouse_active(&self) -> bool {
        self.evdev_mouse_active.load(Ordering::Acquire)
    }

    pub fn latch_only_vsync(&self) -> bool {
        self.latch_only_vsync.load(Ordering::Acquire)
    }
}

/// Preserves sub-`1/256` px remainders across Wayland `wl_fixed_t` quantization.
#[derive(Clone, Copy, Debug, Default)]
pub struct WlFixedCarry {
    rem_x: f64,
    rem_y: f64,
}

impl WlFixedCarry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.rem_x = 0.0;
        self.rem_y = 0.0;
    }

    pub fn quantize(&mut self, dx: f64, dy: f64) -> Option<(f64, f64)> {
        if !dx.is_finite() || !dy.is_finite() {
            return None;
        }
        let tx = dx + self.rem_x;
        let ty = dy + self.rem_y;
        let qx = (tx * WL_FIXED_SCALE).trunc() / WL_FIXED_SCALE;
        let qy = (ty * WL_FIXED_SCALE).trunc() / WL_FIXED_SCALE;
        self.rem_x = tx - qx;
        self.rem_y = ty - qy;
        if qx == 0.0 && qy == 0.0 {
            None
        } else {
            Some((qx, qy))
        }
    }
}

/// Lock-free sender for hot input paths (`winit` and `evdev_mouse`) — never acquires `ws.lock()`.
#[derive(Clone)]
pub struct WaylandInputHandle {
    command_sender: Sender<WaylandCommand>,
    command_ping: Ping,
    relative_acc: Arc<SharedRelativeAccumulator>,
}

impl WaylandInputHandle {
    pub fn new(
        command_sender: Sender<WaylandCommand>,
        command_ping: Ping,
        relative_acc: Arc<SharedRelativeAccumulator>,
    ) -> Self {
        Self {
            command_sender,
            command_ping,
            relative_acc,
        }
    }

    pub fn accumulator(&self) -> &Arc<SharedRelativeAccumulator> {
        &self.relative_acc
    }

    pub fn ping(&self) {
        self.command_ping.ping();
    }

    fn send(&self, cmd: WaylandCommand) {
        let _ = self.command_sender.send(cmd);
        self.command_ping.ping();
    }

    /// Accumulate strictly 1:1 raw hardware deltas (multiplied only by `ATRIUM_MOUSE_SENSITIVITY`).
    pub fn push_relative_motion(&self, dx: f64, dy: f64, now_ns: u64) {
        let sens = mouse_sensitivity();
        self.relative_acc.push_delta(dx * sens, dy * sens, now_ns);
        if !self.relative_acc.latch_only_vsync() {
            self.command_ping.ping();
        }
    }

    /// Atomically flush accumulated relative deltas together with a hardware mouse button event.
    pub fn push_evdev_button_atomic(
        &self,
        pre_dx: f64,
        pre_dy: f64,
        button: u32,
        pressed: bool,
        now_ns: u64,
    ) {
        let sens = mouse_sensitivity();
        if pre_dx != 0.0 || pre_dy != 0.0 {
            self.relative_acc
                .push_delta(pre_dx * sens, pre_dy * sens, now_ns);
        }
        let (dx, dy) = match self.relative_acc.drain() {
            Some(d) => (d.dx, d.dy),
            None => (0.0, 0.0),
        };
        self.send(WaylandCommand::PointerButtonWithDelta {
            dx,
            dy,
            button,
            pressed,
            timestamp_ns: now_ns,
        });
    }

    pub fn send_pointer_motion_to_pane(&self, pane_id: &str, x: f64, y: f64) {
        self.send(WaylandCommand::PointerMotionForPane {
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
        self.send(WaylandCommand::PointerButtonForPane {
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
        self.send(WaylandCommand::TouchDownForPane {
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
        self.send(WaylandCommand::TouchMotionForPane {
            pane_id: pane_id.to_string(),
            slot,
            x,
            y,
            time_ms,
        });
    }

    pub fn send_touch_up(&self, slot: u32, time_ms: u32) {
        self.send(WaylandCommand::TouchUp { slot, time_ms });
    }

    pub fn send_touch_frame(&self) {
        self.send(WaylandCommand::TouchFrame);
    }

    pub fn send_touch_cancel(&self) {
        self.send(WaylandCommand::TouchCancel);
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
        self.send(WaylandCommand::PointerAxisForPane {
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
        self.send(WaylandCommand::KeyboardKeyForPane {
            pane_id: pane_id.to_string(),
            keycode,
            pressed,
        });
    }

    pub fn send_text_to_pane(&self, pane_id: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        self.send(WaylandCommand::TextForPane {
            pane_id: pane_id.to_string(),
            text: text.to_string(),
        });
    }

    pub fn schedule_frame_done(&self, release_at_ns: u64) {
        self.send(WaylandCommand::ScheduleFrameDone { release_at_ns });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    #[test]
    fn shared_accumulator_conserves_deltas_under_concurrent_push_and_drain() {
        let acc = Arc::new(SharedRelativeAccumulator::new());
        let done = Arc::new(AtomicBool::new(false));
        let producer_acc = acc.clone();
        let producer = thread::spawn(move || {
            let mut expected_x = 0.0f64;
            let mut expected_y = 0.0f64;
            for i in 1..=10_000i64 {
                let dx = ((i % 7) as f64 - 3.0) * 0.25;
                let dy = ((i % 5) as f64 - 2.0) * 0.125;
                producer_acc.push_delta(dx, dy, i as u64 * 1000);
                expected_x += dx;
                expected_y += dy;
            }
            (expected_x, expected_y)
        });

        let mut got_x = 0.0f64;
        let mut got_y = 0.0f64;
        let consumer_acc = acc.clone();
        let consumer_done = done.clone();
        let consumer = thread::spawn(move || {
            while !consumer_done.load(Ordering::Acquire) {
                if let Some(d) = consumer_acc.drain() {
                    got_x += d.dx;
                    got_y += d.dy;
                }
                thread::yield_now();
            }
            while let Some(d) = consumer_acc.drain() {
                got_x += d.dx;
                got_y += d.dy;
            }
            (got_x, got_y)
        });

        let (exp_x, exp_y) = producer.join().unwrap();
        done.store(true, Ordering::Release);
        let (sum_x, sum_y) = consumer.join().unwrap();

        assert!((sum_x - exp_x).abs() < 1e-6, "sum_x={sum_x} exp_x={exp_x}");
        assert!((sum_y - exp_y).abs() < 1e-6, "sum_y={sum_y} exp_y={exp_y}");
    }

    #[test]
    fn wl_fixed_carry_preserves_subpixel_deltas_without_deadzone() {
        let mut carry = WlFixedCarry::new();
        let mut emitted_x = 0.0f64;
        let mut emitted_y = 0.0f64;
        for _ in 0..256 {
            if let Some((qx, qy)) = carry.quantize(0.01, -0.02) {
                emitted_x += qx;
                emitted_y += qy;
            }
        }
        assert!(
            (emitted_x - 2.56).abs() <= 1.0 / 256.0 + 1e-9,
            "emitted_x={emitted_x}"
        );
        assert!(
            (emitted_y + 5.12).abs() <= 1.0 / 256.0 + 1e-9,
            "emitted_y={emitted_y}"
        );
    }
}
