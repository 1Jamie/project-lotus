//! Read-only evdev touchscreen monitor (`atrium-evdev-touch`) for Gamescope overlay mode.
//!
//! Opens direct touchscreens `O_RDONLY | O_NONBLOCK` (never `EVIOCGRAB`, never writes)
//! so Gamescope and Steam Overlay keep native input ownership while Atrium overlay
//! gets native multi-touch `SYN_REPORT` frames and a front-loaded atomic pointer
//! debounce gate.

#![cfg(target_os = "linux")]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use inotify::{EventMask, Inotify, WatchMask};
use log::{debug, info, warn};
use winit::event_loop::EventLoopProxy;

use crate::app::EngineCommand;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;

const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;

const BTN_TOUCH: u16 = 0x14a;

const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;

const INPUT_PROP_DIRECT: u16 = 0x01;

const BUS_VIRTUAL: u16 = 0x06;
const BUS_I2C: u16 = 0x18;
const BUS_SPI: u16 = 0x1c;
const VENDOR_VALVE: u16 = 0x28de;

const MAX_TRACKED_SLOTS: usize = 32;
const DEFAULT_POINTER_DEBOUNCE_MS: u64 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvdevTouchPhase {
    Down,
    Move,
    Up,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EvdevTouchPoint {
    pub id: u64,
    pub phase: EvdevTouchPhase,
    pub norm_x: f64,
    pub norm_y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputAbsinfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    time_sec: libc::time_t,
    time_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

#[repr(C)]
struct InputMtRequest {
    code: u32,
    values: [i32; MAX_TRACKED_SLOTS],
}

fn eviocgid() -> libc::c_ulong {
    0x8008_4502
}

fn eviocgname() -> libc::c_ulong {
    0x80ff_4506
}

fn eviocgprop(len: u32) -> libc::c_ulong {
    const IOC_READ: u64 = 2;
    let size = (len as u64) & 0x1fff;
    (IOC_READ << 30) | (size << 16) | ((b'E' as u64) << 8) | 0x09
}

fn eviocgmtslots(len: u32) -> libc::c_ulong {
    const IOC_READ: u64 = 2;
    let size = (len as u64) & 0x1fff;
    (IOC_READ << 30) | (size << 16) | ((b'E' as u64) << 8) | 0x0a
}

fn eviocgbit(ev: u32, len: u32) -> libc::c_ulong {
    const IOC_READ: u64 = 2;
    let nr = 0x20 + ev;
    let size = (len as u64) & 0x1fff;
    (IOC_READ << 30) | (size << 16) | ((b'E' as u64) << 8) | (nr as u64)
}

fn eviocgabs(abs: u16) -> libc::c_ulong {
    const IOC_READ: u64 = 2;
    let nr = 0x40 + (abs as u64);
    let size = std::mem::size_of::<InputAbsinfo>() as u64;
    (IOC_READ << 30) | (size << 16) | ((b'E' as u64) << 8) | nr
}

fn bit_test(bits: &[u8], bit: u16) -> bool {
    let idx = (bit / 8) as usize;
    let mask = 1u8 << (bit % 8);
    bits.get(idx).map(|b| b & mask != 0).unwrap_or(false)
}

fn read_name(fd: RawFd) -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::ioctl(fd, eviocgname(), buf.as_mut_ptr()) };
    if rc < 0 {
        return String::new();
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).to_string()
}

fn read_id(fd: RawFd) -> Option<InputId> {
    let mut id = InputId::default();
    let rc = unsafe { libc::ioctl(fd, eviocgid(), &mut id as *mut InputId) };
    if rc < 0 {
        None
    } else {
        Some(id)
    }
}

fn read_bits(fd: RawFd, ev: u32, bytes: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; bytes];
    let rc = unsafe { libc::ioctl(fd, eviocgbit(ev, bytes as u32), buf.as_mut_ptr()) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(buf)
    }
}

fn read_props(fd: RawFd, bytes: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; bytes];
    let rc = unsafe { libc::ioctl(fd, eviocgprop(bytes as u32), buf.as_mut_ptr()) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(buf)
    }
}

fn read_absinfo(fd: RawFd, abs: u16) -> io::Result<InputAbsinfo> {
    let mut info = InputAbsinfo::default();
    let rc = unsafe { libc::ioctl(fd, eviocgabs(abs), &mut info as *mut InputAbsinfo) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(info)
    }
}

fn read_mt_slots(fd: RawFd, abs_code: u16, num_slots: usize) -> io::Result<Vec<i32>> {
    let slots = num_slots.clamp(1, MAX_TRACKED_SLOTS);
    let mut req = InputMtRequest {
        code: abs_code as u32,
        values: [0; MAX_TRACKED_SLOTS],
    };
    let byte_len = std::mem::size_of::<u32>() + slots * std::mem::size_of::<i32>();
    let rc = unsafe { libc::ioctl(fd, eviocgmtslots(byte_len as u32), &mut req as *mut InputMtRequest) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(req.values[..slots].to_vec())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CalibrationMatrix {
    /// 2x3 row-major affine matrix in normalized [0,1] space:
    /// x' = m[0]*x + m[1]*y + m[2]
    /// y' = m[3]*x + m[4]*y + m[5]
    pub m: [f64; 6],
}

impl CalibrationMatrix {
    pub const fn identity() -> Self {
        Self {
            m: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
        }
    }

    pub fn from_rotation_degrees(deg: u32) -> Self {
        match deg % 360 {
            90 => Self {
                m: [0.0, -1.0, 1.0, 1.0, 0.0, 0.0],
            },
            180 => Self {
                m: [-1.0, 0.0, 1.0, 0.0, -1.0, 1.0],
            },
            270 => Self {
                m: [0.0, 1.0, 0.0, -1.0, 0.0, 1.0],
            },
            _ => Self::identity(),
        }
    }

    pub fn parse_env(raw: &str) -> Option<Self> {
        let vals: Vec<f64> = raw
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<f64>().ok())
            .collect();
        if vals.len() != 6 || vals.iter().any(|v| !v.is_finite()) {
            return None;
        }
        Some(Self {
            m: [vals[0], vals[1], vals[2], vals[3], vals[4], vals[5]],
        })
    }

    pub fn apply(&self, u: f64, v: f64) -> (f64, f64) {
        let x = (self.m[0] * u + self.m[1] * v + self.m[2]).clamp(0.0, 1.0);
        let y = (self.m[3] * u + self.m[4] * v + self.m[5]).clamp(0.0, 1.0);
        (x, y)
    }
}

fn rotation_from_panel_orientation_str(s: &str) -> Option<u32> {
    match s.trim().to_ascii_lowercase().as_str() {
        "normal" => Some(0),
        "left side up" => Some(90),
        "upside down" => Some(180),
        "right side up" => Some(270),
        _ => None,
    }
}

fn detect_drm_panel_rotation() -> Option<u32> {
    let entries = fs::read_dir("/sys/class/drm").ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let status_path = path.join("status");
        let Ok(status) = fs::read_to_string(&status_path) else {
            continue;
        };
        if status.trim() != "connected" {
            continue;
        }
        let orient_path = path.join("panel_orientation");
        if let Ok(orient) = fs::read_to_string(&orient_path) {
            if let Some(deg) = rotation_from_panel_orientation_str(&orient) {
                return Some(deg);
            }
        }
    }
    None
}

fn resolve_calibration() -> CalibrationMatrix {
    if let Ok(raw) = std::env::var("ATRIUM_TOUCH_CALIBRATION_MATRIX") {
        if let Some(mat) = CalibrationMatrix::parse_env(&raw) {
            return mat;
        }
        warn!("[evdev-touch] invalid ATRIUM_TOUCH_CALIBRATION_MATRIX={raw:?}");
    }
    if let Ok(raw) = std::env::var("ATRIUM_TOUCH_ROTATION") {
        if let Ok(deg) = raw.trim().parse::<u32>() {
            return CalibrationMatrix::from_rotation_degrees(deg);
        }
        warn!("[evdev-touch] invalid ATRIUM_TOUCH_ROTATION={raw:?}");
    }
    if let Some(deg) = detect_drm_panel_rotation() {
        info!("[evdev-touch] auto-detected DRM panel_orientation rotation={deg}deg");
        return CalibrationMatrix::from_rotation_degrees(deg);
    }
    CalibrationMatrix::identity()
}

pub fn is_virtual_excluded_device(bustype: u16, vendor: u16, name: &str) -> bool {
    if bustype == BUS_VIRTUAL || vendor == VENDOR_VALVE {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower.contains("steam virtual") || lower.contains("virtual")
}

pub fn device_priority(bustype: u16, name: &str, pinned_filter: Option<&str>) -> Option<u32> {
    let lower = name.to_ascii_lowercase();
    if let Some(filter) = pinned_filter {
        let f = filter.trim().to_ascii_lowercase();
        if !f.is_empty() {
            return if lower.contains(&f) { Some(1000) } else { None };
        }
    }
    const INTERNAL_PREFIXES: &[&str] = &[
        "goodix",
        "fts",
        "ft5",
        "elan",
        "atmel",
        "synaptics",
        "ilitek",
        "novatek",
        "himax",
        "sis",
        "raydium",
        "silead",
        "wacom",
    ];
    let name_match = INTERNAL_PREFIXES.iter().any(|p| lower.contains(p));
    let bus_internal = bustype == BUS_I2C || bustype == BUS_SPI;
    let score = match (name_match, bus_internal) {
        (true, true) => 400,
        (true, false) => 300,
        (false, true) => 200,
        (false, false) => 100,
    };
    Some(score)
}

#[derive(Debug, Clone, Copy, Default)]
struct SlotState {
    tracking_id: i32,
    raw_x: i32,
    raw_y: i32,
    was_down: bool,
    dirty_pos: bool,
    pending_new_down: bool,
    pending_old_up: bool,
}

#[derive(Debug, Clone)]
struct TouchAxisBounds {
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
}

impl TouchAxisBounds {
    fn normalize(&self, raw_x: i32, raw_y: i32, cal: &CalibrationMatrix) -> (f64, f64) {
        let span_x = (self.max_x - self.min_x).max(1) as f64;
        let span_y = (self.max_y - self.min_y).max(1) as f64;
        let u = ((raw_x - self.min_x) as f64 / span_x).clamp(0.0, 1.0);
        let v = ((raw_y - self.min_y) as f64 / span_y).clamp(0.0, 1.0);
        cal.apply(u, v)
    }
}

#[derive(Debug, Clone)]
struct TouchDeviceState {
    is_mt: bool,
    bounds: TouchAxisBounds,
    calibration: CalibrationMatrix,
    max_slots: usize,
    current_slot: usize,
    slots: Vec<SlotState>,
    single_touch_down: bool,
}

impl TouchDeviceState {
    fn new(
        is_mt: bool,
        bounds: TouchAxisBounds,
        calibration: CalibrationMatrix,
        max_slots: usize,
    ) -> Self {
        let count = if is_mt {
            max_slots.clamp(1, MAX_TRACKED_SLOTS)
        } else {
            1
        };
        Self {
            is_mt,
            bounds,
            calibration,
            max_slots: count,
            current_slot: 0,
            slots: vec![SlotState::default(); count],
            single_touch_down: false,
        }
    }

    fn init_empty_tids(&mut self) {
        for s in &mut self.slots {
            s.tracking_id = -1;
            s.was_down = false;
            s.dirty_pos = false;
            s.pending_new_down = false;
            s.pending_old_up = false;
        }
    }

    fn active_count(&self) -> u32 {
        self.slots.iter().filter(|s| s.was_down).count() as u32
    }

    fn handle_event(&mut self, type_: u16, code: u16, value: i32) {
        if self.is_mt {
            match (type_, code) {
                (EV_ABS, ABS_MT_SLOT) => {
                    if value >= 0 {
                        let idx = value as usize;
                        if idx < self.max_slots {
                            self.current_slot = idx;
                        }
                    }
                }
                (EV_ABS, ABS_MT_TRACKING_ID) => {
                    let s = &mut self.slots[self.current_slot];
                    if value >= 0 {
                        if s.was_down && s.tracking_id != value {
                            // Direct tracking_id replacement without an intermediate -1.
                            s.pending_old_up = true;
                        }
                        s.tracking_id = value;
                        s.pending_new_down = true;
                        s.dirty_pos = true;
                    } else {
                        s.tracking_id = -1;
                        if s.was_down {
                            s.pending_old_up = true;
                        }
                        s.pending_new_down = false;
                    }
                }
                (EV_ABS, ABS_MT_POSITION_X) => {
                    let s = &mut self.slots[self.current_slot];
                    s.raw_x = value;
                    s.dirty_pos = true;
                }
                (EV_ABS, ABS_MT_POSITION_Y) => {
                    let s = &mut self.slots[self.current_slot];
                    s.raw_y = value;
                    s.dirty_pos = true;
                }
                (EV_KEY, BTN_TOUCH) if value == 0 => {
                    for s in &mut self.slots {
                        if s.was_down {
                            s.tracking_id = -1;
                            s.pending_old_up = true;
                            s.pending_new_down = false;
                        }
                    }
                }
                _ => {}
            }
        } else {
            let s = &mut self.slots[0];
            match (type_, code) {
                (EV_KEY, BTN_TOUCH) => {
                    let down = value != 0;
                    if down && !self.single_touch_down {
                        self.single_touch_down = true;
                        s.tracking_id = 1;
                        s.pending_new_down = true;
                        s.dirty_pos = true;
                    } else if !down && self.single_touch_down {
                        self.single_touch_down = false;
                        s.tracking_id = -1;
                        if s.was_down {
                            s.pending_old_up = true;
                        }
                        s.pending_new_down = false;
                    }
                }
                (EV_ABS, ABS_X) => {
                    s.raw_x = value;
                    s.dirty_pos = true;
                }
                (EV_ABS, ABS_Y) => {
                    s.raw_y = value;
                    s.dirty_pos = true;
                }
                _ => {}
            }
        }
    }

    fn flush_syn_report(&mut self) -> Vec<EvdevTouchPoint> {
        let mut out = Vec::new();
        for (slot_idx, s) in self.slots.iter_mut().enumerate() {
            let id = slot_idx as u64;
            let (nx, ny) = self.bounds.normalize(s.raw_x, s.raw_y, &self.calibration);
            if s.pending_old_up {
                out.push(EvdevTouchPoint {
                    id,
                    phase: EvdevTouchPhase::Up,
                    norm_x: nx,
                    norm_y: ny,
                });
                s.was_down = false;
                s.pending_old_up = false;
            }
            if s.pending_new_down {
                out.push(EvdevTouchPoint {
                    id,
                    phase: EvdevTouchPhase::Down,
                    norm_x: nx,
                    norm_y: ny,
                });
                s.was_down = true;
                s.pending_new_down = false;
                s.dirty_pos = false;
            } else if s.was_down && s.dirty_pos {
                out.push(EvdevTouchPoint {
                    id,
                    phase: EvdevTouchPhase::Move,
                    norm_x: nx,
                    norm_y: ny,
                });
                s.dirty_pos = false;
            } else {
                s.dirty_pos = false;
            }
        }
        out
    }

    fn apply_resync_snapshot(
        &mut self,
        current_slot: usize,
        tids: &[i32],
        xs: &[i32],
        ys: &[i32],
    ) -> Vec<EvdevTouchPoint> {
        if current_slot < self.max_slots {
            self.current_slot = current_slot;
        }
        let mut out = Vec::new();
        let count = self.max_slots.min(tids.len()).min(xs.len()).min(ys.len());
        for slot_idx in 0..count {
            let s = &mut self.slots[slot_idx];
            let new_tid = tids[slot_idx];
            let new_x = xs[slot_idx];
            let new_y = ys[slot_idx];
            let id = slot_idx as u64;

            s.pending_old_up = false;
            s.pending_new_down = false;
            s.dirty_pos = false;

            if s.was_down && new_tid < 0 {
                let (nx, ny) = self.bounds.normalize(s.raw_x, s.raw_y, &self.calibration);
                out.push(EvdevTouchPoint {
                    id,
                    phase: EvdevTouchPhase::Up,
                    norm_x: nx,
                    norm_y: ny,
                });
                s.tracking_id = -1;
                s.was_down = false;
            } else if !s.was_down && new_tid >= 0 {
                s.tracking_id = new_tid;
                s.raw_x = new_x;
                s.raw_y = new_y;
                s.was_down = true;
                let (nx, ny) = self.bounds.normalize(new_x, new_y, &self.calibration);
                out.push(EvdevTouchPoint {
                    id,
                    phase: EvdevTouchPhase::Down,
                    norm_x: nx,
                    norm_y: ny,
                });
            } else if s.was_down && new_tid >= 0 {
                if s.tracking_id != new_tid {
                    let (old_nx, old_ny) =
                        self.bounds.normalize(s.raw_x, s.raw_y, &self.calibration);
                    out.push(EvdevTouchPoint {
                        id,
                        phase: EvdevTouchPhase::Up,
                        norm_x: old_nx,
                        norm_y: old_ny,
                    });
                    s.tracking_id = new_tid;
                    s.raw_x = new_x;
                    s.raw_y = new_y;
                    let (nx, ny) = self.bounds.normalize(new_x, new_y, &self.calibration);
                    out.push(EvdevTouchPoint {
                        id,
                        phase: EvdevTouchPhase::Down,
                        norm_x: nx,
                        norm_y: ny,
                    });
                } else if s.raw_x != new_x || s.raw_y != new_y {
                    s.raw_x = new_x;
                    s.raw_y = new_y;
                    let (nx, ny) = self.bounds.normalize(new_x, new_y, &self.calibration);
                    out.push(EvdevTouchPoint {
                        id,
                        phase: EvdevTouchPhase::Move,
                        norm_x: nx,
                        norm_y: ny,
                    });
                }
            } else {
                s.tracking_id = -1;
                s.was_down = false;
            }
        }
        out
    }

    fn cancel_all(&mut self) -> bool {
        let had_active = self.slots.iter().any(|s| s.was_down);
        self.init_empty_tids();
        self.single_touch_down = false;
        had_active
    }
}

struct TrackedTouch {
    path: PathBuf,
    name: String,
    priority: u32,
    file: File,
    state: TouchDeviceState,
}

impl TrackedTouch {
    fn probe(path: &Path, pinned_filter: Option<&str>, cal: CalibrationMatrix) -> Option<Self> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
        {
            Ok(f) => f,
            Err(e) => {
                debug!("[evdev-touch] open {}: {}", path.display(), e);
                return None;
            }
        };
        let fd = file.as_raw_fd();
        let id = read_id(fd).unwrap_or_default();
        let name = read_name(fd);
        if is_virtual_excluded_device(id.bustype, id.vendor, &name) {
            debug!(
                "[evdev-touch] skipping virtual/Steam device {} ({:?})",
                path.display(),
                name
            );
            return None;
        }

        let prop_bits = read_props(fd, 8).ok()?;
        if !bit_test(&prop_bits, INPUT_PROP_DIRECT) {
            return None;
        }

        let ev_bits = read_bits(fd, 0, 8).ok()?;
        if !bit_test(&ev_bits, EV_ABS) {
            return None;
        }
        let abs_bits = read_bits(fd, EV_ABS as u32, 16).ok()?;

        let has_mt = bit_test(&abs_bits, ABS_MT_SLOT)
            && bit_test(&abs_bits, ABS_MT_TRACKING_ID)
            && bit_test(&abs_bits, ABS_MT_POSITION_X)
            && bit_test(&abs_bits, ABS_MT_POSITION_Y);

        let (is_mt, bounds, max_slots) = if has_mt {
            let x_info = read_absinfo(fd, ABS_MT_POSITION_X).ok()?;
            let y_info = read_absinfo(fd, ABS_MT_POSITION_Y).ok()?;
            if x_info.maximum <= x_info.minimum || y_info.maximum <= y_info.minimum {
                return None;
            }
            let slot_info = read_absinfo(fd, ABS_MT_SLOT).ok();
            let slots = slot_info
                .map(|s| (s.maximum + 1).clamp(1, MAX_TRACKED_SLOTS as i32) as usize)
                .unwrap_or(10);
            (
                true,
                TouchAxisBounds {
                    min_x: x_info.minimum,
                    max_x: x_info.maximum,
                    min_y: y_info.minimum,
                    max_y: y_info.maximum,
                },
                slots,
            )
        } else {
            let key_bits = read_bits(fd, EV_KEY as u32, 96).ok()?;
            if !bit_test(&abs_bits, ABS_X)
                || !bit_test(&abs_bits, ABS_Y)
                || !bit_test(&key_bits, BTN_TOUCH)
            {
                return None;
            }
            let x_info = read_absinfo(fd, ABS_X).ok()?;
            let y_info = read_absinfo(fd, ABS_Y).ok()?;
            if x_info.maximum <= x_info.minimum || y_info.maximum <= y_info.minimum {
                return None;
            }
            (
                false,
                TouchAxisBounds {
                    min_x: x_info.minimum,
                    max_x: x_info.maximum,
                    min_y: y_info.minimum,
                    max_y: y_info.maximum,
                },
                1,
            )
        };

        let priority = device_priority(id.bustype, &name, pinned_filter)?;
        let mut state = TouchDeviceState::new(is_mt, bounds, cal, max_slots);
        state.init_empty_tids();
        if is_mt {
            if let Ok(slot_info) = read_absinfo(fd, ABS_MT_SLOT) {
                if slot_info.value >= 0 && (slot_info.value as usize) < state.max_slots {
                    state.current_slot = slot_info.value as usize;
                }
            }
        }

        Some(Self {
            path: path.to_path_buf(),
            name,
            priority,
            file,
            state,
        })
    }

    fn drain_discard(&mut self) -> bool {
        let mut buf = [0u8; std::mem::size_of::<InputEvent>() * 64];
        loop {
            match self.file.read(&mut buf) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                Err(_) => return false,
            }
        }
    }

    fn resync_mt_slots(&mut self) -> Option<Vec<EvdevTouchPoint>> {
        if !self.state.is_mt {
            return None;
        }
        let fd = self.file.as_raw_fd();
        let n = self.state.max_slots;
        let tids = read_mt_slots(fd, ABS_MT_TRACKING_ID, n).ok()?;
        let xs = read_mt_slots(fd, ABS_MT_POSITION_X, n).ok()?;
        let ys = read_mt_slots(fd, ABS_MT_POSITION_Y, n).ok()?;
        let cur_slot = read_absinfo(fd, ABS_MT_SLOT)
            .ok()
            .and_then(|s| usize::try_from(s.value).ok())
            .unwrap_or(self.state.current_slot);
        Some(self.state.apply_resync_snapshot(cur_slot, &tids, &xs, &ys))
    }
}

static ENABLED_CONFIG: OnceLock<bool> = OnceLock::new();
static RUNTIME_ENABLED: AtomicU8 = AtomicU8::new(0); // 0 = default/env, 1 = false, 2 = true
static DEBOUNCE_NS: OnceLock<u64> = OnceLock::new();
static RUNTIME_DEBOUNCE_NS: AtomicU64 = AtomicU64::new(u64::MAX);
static RUNTIME_ROTATION: AtomicU8 = AtomicU8::new(0); // 0 = env/auto, 1 = auto, 2..5 = 0/90/180/270
static RUNTIME_CAL_DIRTY: AtomicBool = AtomicBool::new(false);
static STARTED: OnceLock<()> = OnceLock::new();
static OVERLAY_ACTIVE: AtomicBool = AtomicBool::new(false);
static OSK_ACTIVE: AtomicBool = AtomicBool::new(false);
static HAS_OPEN_TOUCH: AtomicBool = AtomicBool::new(false);
static ACTIVE_SLOTS: AtomicU32 = AtomicU32::new(0);
static LAST_TOUCH_NS: AtomicU64 = AtomicU64::new(0);
static TARGET: Mutex<Option<(String, EventLoopProxy<EngineCommand>)>> = Mutex::new(None);
static WAKE_EVENTFD: OnceLock<RawFd> = OnceLock::new();

fn env_enabled() -> bool {
    *ENABLED_CONFIG.get_or_init(|| {
        match std::env::var("ATRIUM_EVDEV_TOUCH")
            .ok()
            .map(|v| v.to_ascii_lowercase())
            .as_deref()
        {
            Some("1") | Some("true") | Some("yes") => true,
            Some("0") | Some("false") | Some("no") => false,
            _ => crate::app::is_gamescope_session_pub(),
        }
    })
}

fn enabled() -> bool {
    match RUNTIME_ENABLED.load(Ordering::Acquire) {
        1 => false,
        2 => true,
        _ => env_enabled(),
    }
}

fn debounce_ns() -> u64 {
    let rt = RUNTIME_DEBOUNCE_NS.load(Ordering::Acquire);
    if rt != u64::MAX {
        return rt;
    }
    *DEBOUNCE_NS.get_or_init(|| {
        let ms = std::env::var("ATRIUM_TOUCH_POINTER_DEBOUNCE_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(DEFAULT_POINTER_DEBOUNCE_MS);
        ms.saturating_mul(1_000_000)
    })
}

pub fn set_user_enabled(on: bool) {
    let next = if on { 2 } else { 1 };
    let prev = RUNTIME_ENABLED.swap(next, Ordering::AcqRel);
    if !on {
        ACTIVE_SLOTS.store(0, Ordering::Release);
    }
    if prev != next {
        wake_thread();
    }
}

pub fn set_debounce_ms(ms: u64) {
    let clamped = ms.clamp(0, 2000);
    RUNTIME_DEBOUNCE_NS.store(clamped.saturating_mul(1_000_000), Ordering::Release);
}

pub fn set_rotation_override(rot: Option<u32>) {
    let code = match rot {
        None => 1,
        Some(0) => 2,
        Some(90) => 3,
        Some(180) => 4,
        Some(270) => 5,
        Some(d) => match d % 360 {
            90 => 3,
            180 => 4,
            270 => 5,
            _ => 2,
        },
    };
    let prev = RUNTIME_ROTATION.swap(code, Ordering::AcqRel);
    if prev != code {
        RUNTIME_CAL_DIRTY.store(true, Ordering::Release);
        wake_thread();
    }
}

fn resolve_runtime_calibration() -> CalibrationMatrix {
    match RUNTIME_ROTATION.load(Ordering::Acquire) {
        1 => {
            if let Some(deg) = detect_drm_panel_rotation() {
                return CalibrationMatrix::from_rotation_degrees(deg);
            }
            CalibrationMatrix::identity()
        }
        2 => CalibrationMatrix::from_rotation_degrees(0),
        3 => CalibrationMatrix::from_rotation_degrees(90),
        4 => CalibrationMatrix::from_rotation_degrees(180),
        5 => CalibrationMatrix::from_rotation_degrees(270),
        _ => resolve_calibration(),
    }
}

#[inline]
pub fn is_actively_monitoring() -> bool {
    enabled()
        && OVERLAY_ACTIVE.load(Ordering::Acquire)
        && !OSK_ACTIVE.load(Ordering::Acquire)
        && HAS_OPEN_TOUCH.load(Ordering::Acquire)
}

#[inline]
pub fn check_pointer_suppressed(
    monitoring: bool,
    active_slots: u32,
    last_touch_ns: u64,
    now_ns: u64,
    debounce_window_ns: u64,
) -> bool {
    if !monitoring {
        return false;
    }
    if active_slots > 0 {
        return true;
    }
    last_touch_ns > 0 && now_ns.saturating_sub(last_touch_ns) < debounce_window_ns
}

/// Front-loaded lock-free gate checked before handling pointer events in overlay mode.
#[inline]
pub fn is_pointer_suppressed(now_ns: u64) -> bool {
    check_pointer_suppressed(
        is_actively_monitoring(),
        ACTIVE_SLOTS.load(Ordering::Acquire),
        LAST_TOUCH_NS.load(Ordering::Acquire),
        now_ns,
        debounce_ns(),
    )
}

fn wake_fd() -> RawFd {
    *WAKE_EVENTFD.get_or_init(|| unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) })
}

fn wake_thread() {
    let fd = wake_fd();
    if fd >= 0 {
        let val: u64 = 1;
        unsafe {
            let _ = libc::write(fd, &val as *const u64 as *const libc::c_void, 8);
        }
    }
}

fn drain_wake_fd() {
    let fd = wake_fd();
    if fd >= 0 {
        let mut val: u64 = 0;
        unsafe {
            let _ = libc::read(fd, &mut val as *mut u64 as *mut libc::c_void, 8);
        }
    }
}

pub fn ensure_started(window_id: String, proxy: EventLoopProxy<EngineCommand>) {
    if let Ok(mut guard) = TARGET.lock() {
        *guard = Some((window_id, proxy));
    }
    if !enabled() {
        return;
    }
    let _ = wake_fd();
    STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("atrium-evdev-touch".into())
            .spawn(run_watcher);
    });
    wake_thread();
}

pub fn set_active(active: bool) {
    let prev = OVERLAY_ACTIVE.swap(active, Ordering::AcqRel);
    if !active {
        ACTIVE_SLOTS.store(0, Ordering::Release);
    }
    if prev != active {
        wake_thread();
    }
}

pub fn set_osk_active(active: bool) {
    let prev = OSK_ACTIVE.swap(active, Ordering::AcqRel);
    if active {
        ACTIVE_SLOTS.store(0, Ordering::Release);
    }
    if prev != active {
        wake_thread();
    }
}

fn scan_best_touchscreen(
    tracked: &mut Option<TrackedTouch>,
    pinned_filter: Option<&str>,
    cal: CalibrationMatrix,
) -> bool {
    if let Some(ref cur) = tracked {
        if !cur.path.exists() {
            info!("[evdev-touch] device vanished: {}", cur.path.display());
            *tracked = None;
            HAS_OPEN_TOUCH.store(false, Ordering::Release);
            ACTIVE_SLOTS.store(0, Ordering::Release);
            return true;
        }
        return false;
    }

    let Ok(entries) = fs::read_dir("/dev/input") else {
        return false;
    };
    let mut best: Option<TrackedTouch> = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if !s.starts_with("event") {
            continue;
        }
        let path = entry.path();
        if let Some(cand) = TrackedTouch::probe(&path, pinned_filter, cal) {
            let replace = match best {
                None => true,
                Some(ref cur) => cand.priority > cur.priority,
            };
            if replace {
                best = Some(cand);
            }
        }
    }

    if let Some(dev) = best {
        info!(
            "[evdev-touch] tracking {} ({:?}, mt={}, slots={}, priority={})",
            dev.path.display(),
            dev.name,
            dev.state.is_mt,
            dev.state.max_slots,
            dev.priority
        );
        *tracked = Some(dev);
        HAS_OPEN_TOUCH.store(true, Ordering::Release);
    } else {
        HAS_OPEN_TOUCH.store(false, Ordering::Release);
    }
    false
}

fn emit_cancel_if_needed(dev: &mut TrackedTouch) {
    if dev.state.cancel_all() {
        ACTIVE_SLOTS.store(0, Ordering::Release);
        if let Ok(guard) = TARGET.lock() {
            if let Some((ref window_id, ref proxy)) = *guard {
                let _ = proxy.send_event(EngineCommand::EvdevTouchCancel {
                    window_id: window_id.clone(),
                });
            }
        }
    } else {
        ACTIVE_SLOTS.store(0, Ordering::Release);
    }
}

fn emit_frame(events: Vec<EvdevTouchPoint>, now_ns: u64, active_count: u32) {
    ACTIVE_SLOTS.store(active_count, Ordering::Release);
    LAST_TOUCH_NS.store(now_ns, Ordering::Release);
    if events.is_empty() {
        return;
    }
    if let Ok(guard) = TARGET.lock() {
        if let Some((ref window_id, ref proxy)) = *guard {
            let time_ms = (now_ns / 1_000_000) as u32;
            let _ = proxy.send_event(EngineCommand::EvdevTouchFrame {
                window_id: window_id.clone(),
                events,
                time_ms,
            });
        }
    }
}

fn run_watcher() {
    let pinned_filter = std::env::var("ATRIUM_EVDEV_TOUCH_DEVICE_NAME").ok();
    let mut cal = resolve_runtime_calibration();
    let mut tracked: Option<TrackedTouch> = None;

    let mut inotify = Inotify::init().ok();
    if let Some(ref mut ino) = inotify {
        if let Err(e) = ino
            .watches()
            .add("/dev/input", WatchMask::CREATE | WatchMask::DELETE | WatchMask::ATTRIB)
        {
            warn!("[evdev-touch] inotify watch failed: {e}");
            inotify = None;
        }
    }

    scan_best_touchscreen(&mut tracked, pinned_filter.as_deref(), cal);

    let mut was_active = false;
    let mut last_rescan = std::time::Instant::now();
    let mut ino_buf = [0u8; 4096];
    let mut read_buf = [0u8; std::mem::size_of::<InputEvent>() * 64];

    loop {
        if RUNTIME_CAL_DIRTY.swap(false, Ordering::AcqRel) {
            cal = resolve_runtime_calibration();
            if let Some(ref mut dev) = tracked {
                dev.state.calibration = cal;
            }
        }
        let active = enabled()
            && OVERLAY_ACTIVE.load(Ordering::Acquire)
            && !OSK_ACTIVE.load(Ordering::Acquire);

        if was_active && !active {
            if let Some(ref mut dev) = tracked {
                emit_cancel_if_needed(dev);
                let _ = dev.drain_discard();
            } else {
                ACTIVE_SLOTS.store(0, Ordering::Release);
            }
        } else if !was_active && active {
            if let Some(ref mut dev) = tracked {
                let _ = dev.drain_discard();
                dev.state.init_empty_tids();
            }
            ACTIVE_SLOTS.store(0, Ordering::Release);
        }
        was_active = active;

        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(3);
        let wfd = wake_fd();
        if wfd >= 0 {
            pfds.push(libc::pollfd {
                fd: wfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let ino_idx = if let Some(ref ino) = inotify {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: ino.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(idx)
        } else {
            None
        };
        let touch_idx = if active {
            if let Some(ref dev) = tracked {
                let idx = pfds.len();
                pfds.push(libc::pollfd {
                    fd: dev.file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                Some(idx)
            } else {
                None
            }
        } else {
            None
        };

        let timeout_ms = if active && tracked.is_some() { 100 } else { 250 };
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            thread::sleep(Duration::from_millis(10));
            continue;
        }

        if wfd >= 0 && !pfds.is_empty() && (pfds[0].revents & libc::POLLIN) != 0 {
            drain_wake_fd();
        }

        let mut need_scan = inotify.is_none() && last_rescan.elapsed() >= Duration::from_secs(3);
        if let Some(idx) = ino_idx {
            if (pfds[idx].revents & libc::POLLIN) != 0 {
                if let Some(ref mut ino) = inotify {
                    while let Ok(events) = ino.read_events(&mut ino_buf) {
                        let mut saw = false;
                        for ev in events {
                            if ev
                                .name
                                .and_then(|n| n.to_str())
                                .is_some_and(|s| s.starts_with("event"))
                            {
                                saw = true;
                            }
                            if ev.mask.contains(EventMask::DELETE) {
                                need_scan = true;
                            }
                        }
                        if saw {
                            need_scan = true;
                        } else {
                            break;
                        }
                    }
                }
            }
        }

        if need_scan {
            last_rescan = std::time::Instant::now();
            if scan_best_touchscreen(&mut tracked, pinned_filter.as_deref(), cal) {
                ACTIVE_SLOTS.store(0, Ordering::Release);
            }
        }

        if !active {
            if let Some(ref mut dev) = tracked {
                if !dev.drain_discard() {
                    info!("[evdev-touch] removed {}", dev.path.display());
                    tracked = None;
                    HAS_OPEN_TOUCH.store(false, Ordering::Release);
                    ACTIVE_SLOTS.store(0, Ordering::Release);
                }
            }
            continue;
        }

        let Some(t_idx) = touch_idx else {
            continue;
        };
        let pfd = pfds[t_idx];
        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            if let Some(mut dev) = tracked.take() {
                info!("[evdev-touch] disconnected {}", dev.path.display());
                emit_cancel_if_needed(&mut dev);
            }
            HAS_OPEN_TOUCH.store(false, Ordering::Release);
            continue;
        }
        if (pfd.revents & libc::POLLIN) == 0 {
            continue;
        }

        let Some(ref mut dev) = tracked else {
            continue;
        };

        let ev_size = std::mem::size_of::<InputEvent>();
        let mut device_dead = false;
        let mut syn_dropped = false;
        let now_ns = crate::pacing::clock_monotonic_ns();

        loop {
            match dev.file.read(&mut read_buf) {
                Ok(n) if n >= ev_size => {
                    let count = n / ev_size;
                    for k in 0..count {
                        let ev: InputEvent = unsafe {
                            std::ptr::read_unaligned(
                                read_buf.as_ptr().add(k * ev_size) as *const InputEvent,
                            )
                        };
                        if ev.type_ == EV_SYN && ev.code == SYN_DROPPED {
                            syn_dropped = true;
                            break;
                        }
                        if ev.type_ == EV_SYN && ev.code == SYN_REPORT {
                            let events = dev.state.flush_syn_report();
                            let active_count = dev.state.active_count();
                            emit_frame(events, now_ns, active_count);
                        } else {
                            dev.state.handle_event(ev.type_, ev.code, ev.value);
                        }
                    }
                    if syn_dropped {
                        break;
                    }
                }
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    device_dead = true;
                    break;
                }
            }
        }

        if device_dead {
            if let Some(mut dev) = tracked.take() {
                info!("[evdev-touch] read error, removing {}", dev.path.display());
                emit_cancel_if_needed(&mut dev);
            }
            HAS_OPEN_TOUCH.store(false, Ordering::Release);
        } else if syn_dropped {
            let _ = dev.drain_discard();
            if let Some(events) = dev.resync_mt_slots() {
                let active_count = dev.state.active_count();
                emit_frame(events, now_ns, active_count);
            } else {
                emit_cancel_if_needed(dev);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_bounds() -> TouchAxisBounds {
        TouchAxisBounds {
            min_x: 0,
            max_x: 1000,
            min_y: 0,
            max_y: 2000,
        }
    }

    #[test]
    fn mt_protocol_b_multi_finger_down_move_up_and_active_count() {
        let mut st = TouchDeviceState::new(true, test_bounds(), CalibrationMatrix::identity(), 5);
        st.init_empty_tids();

        // Two fingers down in one SYN_REPORT batch.
        st.handle_event(EV_ABS, ABS_MT_SLOT, 0);
        st.handle_event(EV_ABS, ABS_MT_TRACKING_ID, 10);
        st.handle_event(EV_ABS, ABS_MT_POSITION_X, 250);
        st.handle_event(EV_ABS, ABS_MT_POSITION_Y, 500);
        st.handle_event(EV_ABS, ABS_MT_SLOT, 1);
        st.handle_event(EV_ABS, ABS_MT_TRACKING_ID, 11);
        st.handle_event(EV_ABS, ABS_MT_POSITION_X, 750);
        st.handle_event(EV_ABS, ABS_MT_POSITION_Y, 1000);
        let f1 = st.flush_syn_report();
        assert_eq!(st.active_count(), 2);
        assert_eq!(f1.len(), 2);
        assert_eq!(f1[0].phase, EvdevTouchPhase::Down);
        assert_eq!(f1[0].id, 0);
        assert!((f1[0].norm_x - 0.25).abs() < 1e-6);
        assert!((f1[0].norm_y - 0.25).abs() < 1e-6);
        assert_eq!(f1[1].phase, EvdevTouchPhase::Down);
        assert_eq!(f1[1].id, 1);

        // Move slot 1 and lift slot 0.
        st.handle_event(EV_ABS, ABS_MT_SLOT, 0);
        st.handle_event(EV_ABS, ABS_MT_TRACKING_ID, -1);
        st.handle_event(EV_ABS, ABS_MT_SLOT, 1);
        st.handle_event(EV_ABS, ABS_MT_POSITION_X, 500);
        let f2 = st.flush_syn_report();
        assert_eq!(st.active_count(), 1);
        assert_eq!(f2.len(), 2);
        assert_eq!(f2[0].phase, EvdevTouchPhase::Up);
        assert_eq!(f2[0].id, 0);
        assert_eq!(f2[1].phase, EvdevTouchPhase::Move);
        assert_eq!(f2[1].id, 1);
        assert!((f2[1].norm_x - 0.5).abs() < 1e-6);
        assert!((f2[1].norm_y - 0.5).abs() < 1e-6);

        // Lift slot 1.
        st.handle_event(EV_ABS, ABS_MT_TRACKING_ID, -1);
        let f3 = st.flush_syn_report();
        assert_eq!(st.active_count(), 0);
        assert_eq!(f3.len(), 1);
        assert_eq!(f3[0].phase, EvdevTouchPhase::Up);
        assert_eq!(f3[0].id, 1);
    }

    #[test]
    fn syn_dropped_resync_diffs_slots_cleanly() {
        let mut st = TouchDeviceState::new(true, test_bounds(), CalibrationMatrix::identity(), 3);
        st.init_empty_tids();

        // Slot 0 and 1 initially down.
        st.handle_event(EV_ABS, ABS_MT_SLOT, 0);
        st.handle_event(EV_ABS, ABS_MT_TRACKING_ID, 1);
        st.handle_event(EV_ABS, ABS_MT_POSITION_X, 100);
        st.handle_event(EV_ABS, ABS_MT_POSITION_Y, 200);
        st.handle_event(EV_ABS, ABS_MT_SLOT, 1);
        st.handle_event(EV_ABS, ABS_MT_TRACKING_ID, 2);
        st.handle_event(EV_ABS, ABS_MT_POSITION_X, 300);
        st.handle_event(EV_ABS, ABS_MT_POSITION_Y, 400);
        let _ = st.flush_syn_report();
        assert_eq!(st.active_count(), 2);

        // Kernel snapshot after SYN_DROPPED:
        // slot 0 lifted (-1), slot 1 moved, slot 2 pressed down.
        let diff = st.apply_resync_snapshot(2, &[-1, 2, 5], &[100, 350, 900], &[200, 400, 1800]);
        assert_eq!(st.active_count(), 2);
        assert_eq!(diff.len(), 3);
        assert_eq!(diff[0].id, 0);
        assert_eq!(diff[0].phase, EvdevTouchPhase::Up);
        assert_eq!(diff[1].id, 1);
        assert_eq!(diff[1].phase, EvdevTouchPhase::Move);
        assert!((diff[1].norm_x - 0.35).abs() < 1e-6);
        assert_eq!(diff[2].id, 2);
        assert_eq!(diff[2].phase, EvdevTouchPhase::Down);
        assert!((diff[2].norm_x - 0.9).abs() < 1e-6);
        assert!((diff[2].norm_y - 0.9).abs() < 1e-6);
    }

    #[test]
    fn calibration_and_rotation_matrices() {
        let r0 = CalibrationMatrix::from_rotation_degrees(0);
        assert_eq!(r0.apply(0.2, 0.8), (0.2, 0.8));

        let r90 = CalibrationMatrix::from_rotation_degrees(90);
        let (x90, y90) = r90.apply(0.2, 0.8);
        assert!((x90 - 0.2).abs() < 1e-9);
        assert!((y90 - 0.2).abs() < 1e-9);

        let r180 = CalibrationMatrix::from_rotation_degrees(180);
        let (x180, y180) = r180.apply(0.2, 0.8);
        assert!((x180 - 0.8).abs() < 1e-9);
        assert!((y180 - 0.2).abs() < 1e-9);

        let r270 = CalibrationMatrix::from_rotation_degrees(270);
        let (x270, y270) = r270.apply(0.2, 0.8);
        assert!((x270 - 0.8).abs() < 1e-9);
        assert!((y270 - 0.8).abs() < 1e-9);

        let custom = CalibrationMatrix::parse_env("0, 1, 0, -1, 0, 1").unwrap();
        assert_eq!(custom, r270);
    }

    #[test]
    fn virtual_device_exclusion_and_internal_priority() {
        assert!(is_virtual_excluded_device(BUS_VIRTUAL, 0x0001, "Foo"));
        assert!(is_virtual_excluded_device(0x03, VENDOR_VALVE, "Steam Controller"));
        assert!(is_virtual_excluded_device(0x03, 0x1234, "Steam Virtual Mouse"));
        assert!(!is_virtual_excluded_device(BUS_I2C, 0x27c6, "Goodix Capacitive TouchScreen"));

        let internal = device_priority(BUS_I2C, "Goodix Capacitive TouchScreen", None).unwrap();
        let external_usb = device_priority(0x03, "Generic USB Touchscreen", None).unwrap();
        assert!(internal > external_usb);

        assert_eq!(
            device_priority(BUS_I2C, "Goodix Capacitive TouchScreen", Some("Generic USB")),
            None
        );
        assert!(device_priority(0x03, "Generic USB Touchscreen", Some("Generic USB")).is_some());
    }

    #[test]
    fn pointer_debounce_gate_behavior() {
        let debounce = 200_000_000u64; // 200ms
        // Inactive monitoring never suppresses pointer.
        assert!(!check_pointer_suppressed(false, 2, 1_000_000_000, 1_000_000_100, debounce));
        // Active slot > 0 always suppresses pointer.
        assert!(check_pointer_suppressed(true, 1, 1_000_000_000, 5_000_000_000, debounce));
        // 0 slots within 200ms suppresses pointer.
        assert!(check_pointer_suppressed(true, 0, 1_000_000_000, 1_199_999_999, debounce));
        // 0 slots at/after 200ms restores pointer.
        assert!(!check_pointer_suppressed(true, 0, 1_000_000_000, 1_200_000_000, debounce));
    }

    #[test]
    fn runtime_settings_overrides_update_enabled_debounce_and_rotation() {
        set_user_enabled(false);
        assert!(!enabled());
        set_user_enabled(true);
        assert!(enabled());

        set_debounce_ms(75);
        assert_eq!(debounce_ns(), 75_000_000);
        set_debounce_ms(5000); // clamped to 2000ms
        assert_eq!(debounce_ns(), 2_000_000_000);

        set_rotation_override(Some(90));
        assert_eq!(
            resolve_runtime_calibration(),
            CalibrationMatrix::from_rotation_degrees(90)
        );
        set_rotation_override(Some(0));
        assert_eq!(resolve_runtime_calibration(), CalibrationMatrix::identity());
    }
}
