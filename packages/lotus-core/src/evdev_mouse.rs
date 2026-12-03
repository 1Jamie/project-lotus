//! Read-only evdev mouse thread (`atrium-evdev-mouse`) for game mode.
//!
//! Opens relative mice `O_RDONLY | O_NONBLOCK` (never `EVIOCGRAB`) so Gamescope
//! and Steam Overlay keep native mouse ownership while locked FPS aim gets raw
//! `REL_X`/`REL_Y` deltas and atomic mouse button ordering off the render thread.

#![cfg(target_os = "linux")]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use inotify::{EventMask, Inotify, WatchMask};
use log::{debug, info, warn};

use crate::wayland::input_pipe::WaylandInputHandle;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const SYN_REPORT: u16 = 0;

const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;

const BTN_LEFT: u16 = 0x110;
const BTN_TASK: u16 = 0x117;
const BTN_GAMEPAD: u16 = 0x130;
const BTN_TOOL_FINGER: u16 = 0x145;

#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    time_sec: libc::time_t,
    time_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

fn eviocgname() -> libc::c_ulong {
    0x80ff_4506
}

fn eviocgbit(ev: u32, len: u32) -> libc::c_ulong {
    const IOC_READ: u64 = 2;
    let nr = 0x20 + ev;
    let size = (len as u64) & 0x1fff;
    (IOC_READ << 30) | (size << 16) | ((b'E' as u64) << 8) | (nr as u64)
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

fn read_bits(fd: RawFd, ev: u32, bytes: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; bytes];
    let rc = unsafe { libc::ioctl(fd, eviocgbit(ev, bytes as u32), buf.as_mut_ptr()) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(buf)
    }
}

struct TrackedMouse {
    path: PathBuf,
    file: File,
    syn_dx: i32,
    syn_dy: i32,
}

impl TrackedMouse {
    fn open(path: &Path) -> Option<Self> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
        {
            Ok(f) => f,
            Err(e) => {
                debug!("[evdev-mouse] open {}: {}", path.display(), e);
                return None;
            }
        };
        let fd = file.as_raw_fd();
        let ev_bits = read_bits(fd, 0, 8).ok()?;
        if !bit_test(&ev_bits, EV_REL) || !bit_test(&ev_bits, EV_KEY) {
            return None;
        }
        let rel_bits = read_bits(fd, EV_REL as u32, 8).ok()?;
        if !bit_test(&rel_bits, REL_X) || !bit_test(&rel_bits, REL_Y) {
            return None;
        }
        let key_bits = read_bits(fd, EV_KEY as u32, 96).ok()?;
        if !bit_test(&key_bits, BTN_LEFT) {
            return None;
        }
        // Skip touchpads / gamepads that don't behave as standard mice.
        if bit_test(&key_bits, BTN_TOOL_FINGER) || bit_test(&key_bits, BTN_GAMEPAD) {
            return None;
        }
        let name = read_name(fd);
        info!("[evdev-mouse] tracking {} ({:?})", path.display(), name);
        Some(Self {
            path: path.to_path_buf(),
            file,
            syn_dx: 0,
            syn_dy: 0,
        })
    }

    fn drain_discard(&mut self) -> bool {
        let mut buf = [0u8; std::mem::size_of::<InputEvent>() * 64];
        loop {
            match self.file.read(&mut buf) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.syn_dx = 0;
                    self.syn_dy = 0;
                    return true;
                }
                Err(_) => return false,
            }
        }
    }
}

static DISABLED: OnceLock<bool> = OnceLock::new();
static RUNTIME_ENABLED: AtomicU8 = AtomicU8::new(0); // 0 = env/default, 1 = disabled, 2 = enabled
static STARTED: OnceLock<()> = OnceLock::new();
static CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static HAS_OPEN_MOUSE: AtomicBool = AtomicBool::new(false);
static TARGET: Mutex<Option<WaylandInputHandle>> = Mutex::new(None);
static WAKE_EVENTFD: OnceLock<RawFd> = OnceLock::new();

fn env_disabled() -> bool {
    *DISABLED.get_or_init(|| {
        matches!(
            std::env::var("ATRIUM_EVDEV_MOUSE").as_deref(),
            Ok("0") | Ok("false")
        )
    })
}

fn disabled() -> bool {
    match RUNTIME_ENABLED.load(Ordering::Acquire) {
        1 => true,
        2 => false,
        _ => env_disabled(),
    }
}

pub fn set_user_enabled(on: bool) {
    let next = if on { 2 } else { 1 };
    let prev = RUNTIME_ENABLED.swap(next, Ordering::AcqRel);
    sync_acc_flag();
    if prev != next {
        wake_thread();
    }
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

fn sync_acc_flag() {
    let supplying = !disabled()
        && CAPTURE_ACTIVE.load(Ordering::Acquire)
        && HAS_OPEN_MOUSE.load(Ordering::Acquire);
    if let Ok(guard) = TARGET.lock() {
        if let Some(ref h) = *guard {
            h.accumulator().set_evdev_mouse_active(supplying);
        }
    }
}

pub fn is_supplying_mouse() -> bool {
    !disabled()
        && CAPTURE_ACTIVE.load(Ordering::Acquire)
        && HAS_OPEN_MOUSE.load(Ordering::Acquire)
}

pub fn set_target(target: Option<WaylandInputHandle>) {
    if let Ok(mut guard) = TARGET.lock() {
        if let Some(ref prev) = *guard {
            prev.accumulator().set_evdev_mouse_active(false);
            prev.accumulator().clear();
        }
        *guard = target;
    }
    sync_acc_flag();
    wake_thread();
}

pub fn set_capture_active(active: bool) {
    let prev = CAPTURE_ACTIVE.swap(active, Ordering::AcqRel);
    sync_acc_flag();
    if prev != active {
        wake_thread();
    }
}

pub fn ensure_started(target: WaylandInputHandle) {
    if disabled() {
        target.accumulator().set_evdev_mouse_active(false);
        return;
    }
    if let Ok(mut guard) = TARGET.lock() {
        *guard = Some(target);
    }
    sync_acc_flag();
    let _ = wake_fd();
    STARTED.get_or_init(|| {
        let _ = thread::Builder::new()
            .name("atrium-evdev-mouse".into())
            .spawn(run_watcher);
    });
    wake_thread();
}

fn scan_mice(tracked: &mut Vec<TrackedMouse>) {
    let Ok(entries) = fs::read_dir("/dev/input") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if !s.starts_with("event") {
            continue;
        }
        let path = entry.path();
        if tracked.iter().any(|m| m.path == path) {
            continue;
        }
        if let Some(mouse) = TrackedMouse::open(&path) {
            tracked.push(mouse);
        }
    }
    let has = !tracked.is_empty();
    let prev = HAS_OPEN_MOUSE.swap(has, Ordering::AcqRel);
    if prev != has {
        sync_acc_flag();
    }
}

fn release_held_buttons(pressed_mask: &mut u8, handle: &WaylandInputHandle, now_ns: u64) {
    if *pressed_mask == 0 {
        return;
    }
    for bit in 0..8u8 {
        if (*pressed_mask & (1 << bit)) != 0 {
            handle.push_evdev_button_atomic(0.0, 0.0, (BTN_LEFT as u32) + bit as u32, false, now_ns);
        }
    }
    *pressed_mask = 0;
}

fn run_watcher() {
    let mut tracked: Vec<TrackedMouse> = Vec::new();
    let mut inotify = Inotify::init().ok();
    if let Some(ref mut ino) = inotify {
        if let Err(e) = ino
            .watches()
            .add("/dev/input", WatchMask::CREATE | WatchMask::DELETE | WatchMask::ATTRIB)
        {
            warn!("[evdev-mouse] inotify watch failed: {e}");
            inotify = None;
        }
    }
    scan_mice(&mut tracked);

    let mut was_active = false;
    let mut pressed_buttons: u8 = 0;
    let mut last_wake_ping_ns: u64 = 0;
    let mut unpinged_delta = false;
    let mut last_rescan = std::time::Instant::now();
    let mut ino_buf = [0u8; 4096];
    let mut read_buf = [0u8; std::mem::size_of::<InputEvent>() * 64];

    loop {
        let active = CAPTURE_ACTIVE.load(Ordering::Acquire);
        let handle = TARGET.lock().ok().and_then(|g| g.clone());

        if was_active && !active {
            if let Some(ref h) = handle {
                let now_ns = crate::pacing::clock_monotonic_ns();
                release_held_buttons(&mut pressed_buttons, h, now_ns);
                h.accumulator().clear();
                h.accumulator().set_evdev_mouse_active(false);
            }
            unpinged_delta = false;
        } else if !was_active && active {
            for m in tracked.iter_mut() {
                let _ = m.drain_discard();
            }
            if let Some(ref h) = handle {
                h.accumulator().clear();
                h.accumulator().set_evdev_mouse_active(!tracked.is_empty());
            }
            unpinged_delta = false;
        }
        was_active = active;

        let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(tracked.len() + 2);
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
        let mouse_start = pfds.len();
        if active {
            for m in &tracked {
                pfds.push(libc::pollfd {
                    fd: m.file.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }

        // Fixed 1ms flush timeout only while an unpinged delta is pending; otherwise block cleanly.
        let timeout_ms = if !active {
            250
        } else if unpinged_delta {
            1
        } else {
            100
        };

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
            scan_mice(&mut tracked);
        }

        if !active {
            let mut drop_indices = Vec::new();
            for (i, m) in tracked.iter_mut().enumerate() {
                if !m.drain_discard() {
                    drop_indices.push(i);
                }
            }
            if !drop_indices.is_empty() {
                for i in drop_indices.into_iter().rev() {
                    tracked.remove(i);
                }
                HAS_OPEN_MOUSE.store(!tracked.is_empty(), Ordering::Release);
                sync_acc_flag();
            }
            continue;
        }

        let Some(ref handle) = handle else {
            for m in tracked.iter_mut() {
                let _ = m.drain_discard();
            }
            continue;
        };

        let sens = crate::wayland::input_pipe::mouse_sensitivity();
        let ev_size = std::mem::size_of::<InputEvent>();
        let mut dead_mice = Vec::new();
        let now_ns = crate::pacing::clock_monotonic_ns();

        for (mi, pfd) in pfds[mouse_start..].iter().enumerate() {
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                dead_mice.push(mi);
                continue;
            }
            if (pfd.revents & libc::POLLIN) == 0 {
                continue;
            }
            let mouse = &mut tracked[mi];
            loop {
                match mouse.file.read(&mut read_buf) {
                    Ok(n) if n >= ev_size => {
                        let count = n / ev_size;
                        for k in 0..count {
                            let ev: InputEvent = unsafe {
                                std::ptr::read_unaligned(
                                    read_buf.as_ptr().add(k * ev_size) as *const InputEvent,
                                )
                            };
                            match ev.type_ {
                                EV_REL => {
                                    if ev.code == REL_X {
                                        mouse.syn_dx = mouse.syn_dx.saturating_add(ev.value);
                                    } else if ev.code == REL_Y {
                                        mouse.syn_dy = mouse.syn_dy.saturating_add(ev.value);
                                    }
                                }
                                EV_KEY if (BTN_LEFT..=BTN_TASK).contains(&ev.code) => {
                                    if ev.value == 2 {
                                        continue; // ignore key autorepeat
                                    }
                                    let pressed = ev.value != 0;
                                    let bit = (ev.code - BTN_LEFT) as u8;
                                    if pressed {
                                        pressed_buttons |= 1 << bit;
                                    } else {
                                        pressed_buttons &= !(1 << bit);
                                    }
                                    handle.push_evdev_button_atomic(
                                        mouse.syn_dx as f64,
                                        mouse.syn_dy as f64,
                                        ev.code as u32,
                                        pressed,
                                        now_ns,
                                    );
                                    mouse.syn_dx = 0;
                                    mouse.syn_dy = 0;
                                    unpinged_delta = false;
                                    last_wake_ping_ns = now_ns;
                                    crate::pacing::note_input_hw_sample(true);
                                }
                                EV_SYN if ev.code == SYN_REPORT => {
                                    if mouse.syn_dx != 0 || mouse.syn_dy != 0 {
                                        let dx = mouse.syn_dx as f64 * sens;
                                        let dy = mouse.syn_dy as f64 * sens;
                                        mouse.syn_dx = 0;
                                        mouse.syn_dy = 0;
                                        handle.accumulator().push_delta(dx, dy, now_ns);
                                        crate::pacing::note_input_hw_sample(true);
                                        if !handle.accumulator().latch_only_vsync() {
                                            if last_wake_ping_ns == 0
                                                || now_ns.saturating_sub(last_wake_ping_ns)
                                                    >= 1_000_000
                                            {
                                                handle.ping();
                                                last_wake_ping_ns = now_ns;
                                                unpinged_delta = false;
                                            } else {
                                                unpinged_delta = true;
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(_) => break,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        dead_mice.push(mi);
                        break;
                    }
                }
            }
        }

        // Flush any trailing fractional-ms delta once the stream settles (or 1ms elapsed).
        if unpinged_delta && now_ns.saturating_sub(last_wake_ping_ns) >= 1_000_000 {
            if !handle.accumulator().latch_only_vsync() {
                handle.ping();
            }
            last_wake_ping_ns = now_ns;
            unpinged_delta = false;
        }

        if !dead_mice.is_empty() {
            for i in dead_mice.into_iter().rev() {
                info!("[evdev-mouse] removed {}", tracked[i].path.display());
                tracked.remove(i);
            }
            HAS_OPEN_MOUSE.store(!tracked.is_empty(), Ordering::Release);
            sync_acc_flag();
        }
    }
}
