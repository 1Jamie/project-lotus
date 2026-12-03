//! Output-scoped presentation clock (VRR vs fixed VSync) and game vs UI activity hysteresis.

#[cfg(target_os = "linux")]
use crate::app::is_gamescope_session_pub;
#[cfg(target_os = "linux")]
use crate::window::WindowInstance;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(target_os = "linux")]
pub(crate) static NESTED_LAST_PRIMARY_COMMIT_NS: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "linux")]
fn nest_monotonic_ns() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_nanos() as u64
}

#[cfg(target_os = "linux")]
pub(crate) fn note_primary_game_commit() {
    NESTED_LAST_PRIMARY_COMMIT_NS.store(nest_monotonic_ns(), Ordering::SeqCst);
}

#[cfg(target_os = "linux")]
pub(crate) fn game_commit_fresh(max_age: Duration) -> bool {
    let last = NESTED_LAST_PRIMARY_COMMIT_NS.load(Ordering::SeqCst);
    if last == 0 {
        return false;
    }
    nest_monotonic_ns().saturating_sub(last) < max_age.as_nanos() as u64
}

#[cfg(target_os = "linux")]
pub fn window_is_viewable(instance: &WindowInstance) -> bool {
    if instance.zero_size {
        return false;
    }
    if is_gamescope_session_pub() {
        return true;
    }
    if instance.os_minimized {
        return false;
    }
    !instance.os_occluded
}

/// Milliseconds without a primary commit before overlay-driven presents are allowed.
#[cfg(target_os = "linux")]
pub const PACING_IDLE_MS: u64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacingPolicy {
    /// Mailbox. The scanning CRTC has variable refresh enabled, or
    /// `ATRIUM_PACING=vrr`. A frame slower than the max refresh stays up
    /// until the next one; the panel does not insert a spare vblank.
    VrrPassthrough,
    /// FIFO. The scanning CRTC is fixed, or `ATRIUM_PACING=fixed`. A frame
    /// slower than the refresh is repeated for the spare vblanks. Mailbox
    /// here reorders that spare vblank back onto the previous image.
    /// The nested compositor latches client commits in order and keeps the
    /// scanned-out wl_buffer until a strictly newer frame has been presented,
    /// so a late frame holds instead of rewriting the image still on screen.
    /// Under gamescope this is interval 0 + one software pageflip per refresh
    /// (Xwayland cannot do real eglSwapInterval(1) FIFO).
    FixedVsyncLocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentActivity {
    /// Primary has committed within `PACING_IDLE_MS`.
    GameActive,
    /// Cold boot, loading, or no primary commit for ≥ `PACING_IDLE_MS`.
    UiIdle,
}

#[cfg(target_os = "linux")]
static RUNTIME_PACING_OVERRIDE: AtomicU8 = AtomicU8::new(0); // 0 = auto/env, 1 = vrr, 2 = fixed

#[cfg(target_os = "linux")]
pub fn set_runtime_pacing_override(mode: &str) {
    let code = match mode.trim().to_ascii_lowercase().as_str() {
        "vrr" | "mailbox" => 1,
        "fixed" | "vsync" => 2,
        _ => 0,
    };
    RUNTIME_PACING_OVERRIDE.store(code, Ordering::Release);
}

#[cfg(target_os = "linux")]
fn pacing_override() -> Option<PacingPolicy> {
    match RUNTIME_PACING_OVERRIDE.load(Ordering::Acquire) {
        1 => return Some(PacingPolicy::VrrPassthrough),
        2 => return Some(PacingPolicy::FixedVsyncLocked),
        _ => {}
    }
    let Ok(v) = std::env::var("ATRIUM_PACING") else {
        return None;
    };
    match v.to_ascii_lowercase().as_str() {
        "vrr" | "mailbox" | "0" => Some(PacingPolicy::VrrPassthrough),
        "fixed" | "vsync" | "1" => Some(PacingPolicy::FixedVsyncLocked),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn encode_vrr_cache(value: Option<bool>) -> u8 {
    match value {
        None => 1,
        Some(false) => 2,
        Some(true) => 3,
    }
}

#[cfg(target_os = "linux")]
fn decode_vrr_cache(raw: u8) -> Option<bool> {
    match raw {
        2 => Some(false),
        3 => Some(true),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn vrr_label(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "1",
        Some(false) => "0",
        None => "unreadable",
    }
}

/// `VRR_ENABLED` on every CRTC that is actually scanning a connected output.
///
/// Steam and gamescope advertise adaptive sync to the client even when the
/// docked panel is locked. The CRTC flag is the scanout. `None` means DRM
/// could not be read; callers keep the gamescope-session fallback.
///
/// Polled on a background thread every 2s so `DRM_IOCTL_MODE_GETCONNECTOR`
/// never stalls the host present thread.
#[cfg(target_os = "linux")]
fn output_vrr_enabled() -> Option<bool> {
    static VRR_CACHE: AtomicU8 = AtomicU8::new(0);
    static VRR_THREAD_STARTED: AtomicBool = AtomicBool::new(false);

    let cached = VRR_CACHE.load(Ordering::Acquire);
    if cached != 0 {
        return decode_vrr_cache(cached);
    }

    let initial = probe_output_vrr();
    let encoded = encode_vrr_cache(initial);
    if VRR_CACHE
        .compare_exchange(0, encoded, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        log::info!("[lotus-pacing] scanout VRR_ENABLED={}", vrr_label(initial));
    }

    if !VRR_THREAD_STARTED.swap(true, Ordering::AcqRel) {
        let _ = std::thread::Builder::new()
            .name("atrium-vrr-probe".into())
            .spawn(move || {
                let mut prev = VRR_CACHE.load(Ordering::Acquire);
                loop {
                    std::thread::sleep(Duration::from_millis(2000));
                    let value = probe_output_vrr();
                    let next = encode_vrr_cache(value);
                    if next != prev {
                        VRR_CACHE.store(next, Ordering::Release);
                        log::info!("[lotus-pacing] scanout VRR_ENABLED={}", vrr_label(value));
                        prev = next;
                    }
                }
            });
    }

    decode_vrr_cache(VRR_CACHE.load(Ordering::Acquire))
}

#[cfg(target_os = "linux")]
fn probe_output_vrr() -> Option<bool> {
    let dir = std::fs::read_dir("/dev/dri").ok()?;
    let mut enabled = Vec::new();
    for entry in dir.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        if let Some(card) = scan_drm_card(&entry.path()) {
            enabled.extend(card);
        }
    }
    if enabled.is_empty() {
        return None;
    }
    // Mixed outputs (one varying, one locked) stay FIFO. A locked panel
    // in the mix is the one that flashes the previous frame.
    Some(enabled.iter().all(|on| *on))
}

#[cfg(target_os = "linux")]
fn scan_drm_card(path: &std::path::Path) -> Option<Vec<bool>> {
    use std::os::unix::ffi::OsStrExt;
    let mut c_path = path.as_os_str().as_bytes().to_vec();
    c_path.push(0);
    let fd = unsafe { libc::open(c_path.as_ptr() as *const libc::c_char, libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let result = unsafe { scan_drm_fd(fd) };
    unsafe { libc::close(fd) };
    result
}

#[cfg(target_os = "linux")]
const DRM_IOCTL_MODE_GETRESOURCES: libc::c_ulong = 0xc04064a0;
#[cfg(target_os = "linux")]
const DRM_IOCTL_MODE_GETCONNECTOR: libc::c_ulong = 0xc05064a7;
#[cfg(target_os = "linux")]
const DRM_IOCTL_MODE_GETENCODER: libc::c_ulong = 0xc01464a6;
#[cfg(target_os = "linux")]
const DRM_IOCTL_MODE_GETPROPERTY: libc::c_ulong = 0xc04064aa;
#[cfg(target_os = "linux")]
const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: libc::c_ulong = 0xc02064b9;
#[cfg(target_os = "linux")]
const DRM_MODE_OBJECT_CRTC: u32 = 0xcccc_cccc;
#[cfg(target_os = "linux")]
const DRM_MODE_CONNECTED: u32 = 1;

#[cfg(target_os = "linux")]
#[repr(C)]
struct DrmModeCardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct DrmModeGetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct DrmModeGetEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct DrmModeGetProperty {
    values_ptr: u64,
    enum_blob_ptr: u64,
    prop_id: u32,
    flags: u32,
    name: [u8; 32],
    count_values: u32,
    count_enum_blobs: u32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct DrmModeObjGetProperties {
    props_ptr: u64,
    prop_values_ptr: u64,
    count_props: u32,
    obj_id: u32,
    obj_type: u32,
    pad: u32,
}

#[cfg(target_os = "linux")]
unsafe fn scan_drm_fd(fd: libc::c_int) -> Option<Vec<bool>> {
    let mut res = std::mem::zeroed::<DrmModeCardRes>();
    if libc::ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res) != 0 || res.count_connectors == 0 {
        return None;
    }
    let mut fbs = vec![0u32; res.count_fbs.max(1) as usize];
    let mut crtcs = vec![0u32; res.count_crtcs.max(1) as usize];
    let mut conns = vec![0u32; res.count_connectors as usize];
    let mut encoders = vec![0u32; res.count_encoders.max(1) as usize];
    res.fb_id_ptr = fbs.as_mut_ptr() as u64;
    res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
    res.connector_id_ptr = conns.as_mut_ptr() as u64;
    res.encoder_id_ptr = encoders.as_mut_ptr() as u64;
    if libc::ioctl(fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res) != 0 {
        return None;
    }

    let mut names: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
    let mut enabled = Vec::new();
    for &connector_id in conns.iter().take(res.count_connectors as usize) {
        let mut conn = std::mem::zeroed::<DrmModeGetConnector>();
        let mut dummy_mode = [0u8; 68];
        conn.connector_id = connector_id;
        // drmModeGetConnectorCurrent pattern: non-zero count_modes/modes_ptr
        // avoids kernel-triggered EDID I2C/DP-AUX hardware probes.
        conn.count_modes = 1;
        conn.modes_ptr = dummy_mode.as_mut_ptr() as u64;
        if libc::ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut conn) != 0 {
            continue;
        }
        let mut modes = vec![0u8; conn.count_modes.max(1) as usize * 68];
        let mut props = vec![0u32; conn.count_props.max(1) as usize];
        let mut vals = vec![0u64; conn.count_props.max(1) as usize];
        let mut encs = vec![0u32; conn.count_encoders.max(1) as usize];
        conn.modes_ptr = modes.as_mut_ptr() as u64;
        conn.props_ptr = props.as_mut_ptr() as u64;
        conn.prop_values_ptr = vals.as_mut_ptr() as u64;
        conn.encoders_ptr = encs.as_mut_ptr() as u64;
        if libc::ioctl(fd, DRM_IOCTL_MODE_GETCONNECTOR, &mut conn) != 0 || conn.connection != DRM_MODE_CONNECTED || conn.encoder_id == 0 {
            continue;
        }
        let mut enc = std::mem::zeroed::<DrmModeGetEncoder>();
        enc.encoder_id = conn.encoder_id;
        if libc::ioctl(fd, DRM_IOCTL_MODE_GETENCODER, &mut enc) != 0 || enc.crtc_id == 0 {
            continue;
        }
        if let Some(on) = crtc_vrr_enabled(fd, enc.crtc_id, &mut names) {
            enabled.push(on);
        }
    }
    Some(enabled)
}

#[cfg(target_os = "linux")]
unsafe fn crtc_vrr_enabled(
    fd: libc::c_int,
    crtc_id: u32,
    names: &mut std::collections::HashMap<u32, String>,
) -> Option<bool> {
    let mut obj = std::mem::zeroed::<DrmModeObjGetProperties>();
    obj.obj_id = crtc_id;
    obj.obj_type = DRM_MODE_OBJECT_CRTC;
    if libc::ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut obj) != 0 || obj.count_props == 0 {
        return None;
    }
    let mut props = vec![0u32; obj.count_props as usize];
    let mut vals = vec![0u64; obj.count_props as usize];
    obj.props_ptr = props.as_mut_ptr() as u64;
    obj.prop_values_ptr = vals.as_mut_ptr() as u64;
    if libc::ioctl(fd, DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut obj) != 0 {
        return None;
    }
    for i in 0..obj.count_props as usize {
        if prop_name(fd, props[i], names).as_deref() == Some("VRR_ENABLED") {
            return Some(vals[i] != 0);
        }
    }
    None
}

#[cfg(target_os = "linux")]
unsafe fn prop_name(
    fd: libc::c_int,
    prop_id: u32,
    names: &mut std::collections::HashMap<u32, String>,
) -> Option<String> {
    if let Some(name) = names.get(&prop_id) {
        return Some(name.clone());
    }
    let mut prop = std::mem::zeroed::<DrmModeGetProperty>();
    prop.prop_id = prop_id;
    if libc::ioctl(fd, DRM_IOCTL_MODE_GETPROPERTY, &mut prop) != 0 {
        return None;
    }
    let len = prop.name.iter().position(|b| *b == 0).unwrap_or(prop.name.len());
    let name = String::from_utf8_lossy(&prop.name[..len]).into_owned();
    names.insert(prop_id, name.clone());
    Some(name)
}

#[cfg(target_os = "linux")]
pub fn resolve_pacing_policy() -> PacingPolicy {
    if let Some(policy) = pacing_override() {
        return policy;
    }
    match output_vrr_enabled() {
        Some(true) => PacingPolicy::VrrPassthrough,
        Some(false) => PacingPolicy::FixedVsyncLocked,
        None => {
            if is_gamescope_session_pub() {
                PacingPolicy::VrrPassthrough
            } else {
                PacingPolicy::FixedVsyncLocked
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn resolve_pacing_policy() -> PacingPolicy {
    PacingPolicy::FixedVsyncLocked
}

#[cfg(target_os = "linux")]
pub fn present_activity(instance: &WindowInstance) -> PresentActivity {
    if instance.nested_compositor.is_none() {
        return PresentActivity::UiIdle;
    }
    if game_commit_fresh(Duration::from_millis(PACING_IDLE_MS)) {
        PresentActivity::GameActive
    } else {
        PresentActivity::UiIdle
    }
}

/// Interval 0 (mailbox / non-blocking swap).
///
/// Real VRR wants mailbox. Gamescope Xwayland also needs interval 0: interval 1
/// either deadlocks on buffer release or returns without waiting, so Fixed under
/// gamescope phase-aligns in software (`fixed_present_ready`) instead.
#[cfg(target_os = "linux")]
pub fn wants_immediate_swap(instance: &WindowInstance) -> bool {
    instance.pacing_policy == PacingPolicy::VrrPassthrough || is_gamescope_session_pub()
}

/// Software FIFO for Fixed + interval 0 (gamescope): at most one host pageflip per
/// refresh period so the mailbox never holds a previous image for a spare vblank.
#[cfg(target_os = "linux")]
pub fn fixed_software_fifo(instance: &WindowInstance) -> bool {
    instance.pacing_policy == PacingPolicy::FixedVsyncLocked && wants_immediate_swap(instance)
}

/// Unified SoftFifo enforcement predicate shared by `about_to_wait`, `RedrawRequested`,
/// and `atrium_host_present` so `UiIdle` never falls back to a relative timer while
/// the presenter still enforces the absolute deadline grid.
#[cfg(target_os = "linux")]
pub fn soft_fifo_enforced(instance: &WindowInstance) -> bool {
    window_is_viewable(instance)
        && fixed_software_fifo(instance)
        && (instance.game_mode || present_activity(instance) == PresentActivity::GameActive)
}

/// Hold nest `previous_dmabuf` across the spare vblank under gamescope Fixed.
/// Releasing on the non-blocking swap return lets DXVK rewrite a buffer that may
/// still be the mailbox "previous" on the next outer scan.
#[cfg(target_os = "linux")]
pub fn defer_nest_buffer_release(instance: &WindowInstance) -> bool {
    fixed_software_fifo(instance) && instance.nested_compositor.is_some()
}

/// Guard A: never block the main thread on interval=1 when the host window is hidden.
#[cfg(target_os = "linux")]
pub fn host_should_skip_blocking_present(instance: &WindowInstance) -> bool {
    !window_is_viewable(instance)
        && instance.pacing_policy == PacingPolicy::FixedVsyncLocked
        && instance.nested_compositor.is_some()
}

/// Fixed SoftFifo under gamescope must keep presenting the held frame on every
/// refresh while the game is live. Game-only wakes leave spare vblanks to the
/// outer mailbox, which reorders the previous image ("one frame rewind") when
/// the game sits much below the panel rate.
#[cfg(target_os = "linux")]
pub fn wants_fixed_hold_cadence(instance: &WindowInstance) -> bool {
    // Keep SoftFifo spare-vblank holds while the nest is live — including under
    // the overlay — so opening chrome does not free-run the mailbox at panel Hz.
    fixed_software_fifo(instance)
        && window_is_viewable(instance)
        && present_activity(instance) == PresentActivity::GameActive
}

/// True when the gamescope backup cadence thread should kick even though a
/// primary commit landed recently. Fixed SoftFifo needs spare-vblank holds;
/// VRR must never free-run at panel max.
#[cfg(target_os = "linux")]
pub fn cadence_fills_spare_vblanks() -> bool {
    resolve_pacing_policy() == PacingPolicy::FixedVsyncLocked && is_gamescope_session_pub()
}

#[cfg(target_os = "linux")]
pub fn wants_stall_present_timer(instance: &WindowInstance) -> bool {
    if instance.nested_compositor.is_none() {
        return is_gamescope_session_pub();
    }
    let activity = present_activity(instance);
    match instance.pacing_policy {
        // Idle only — GameActive must stay game-commit driven so adaptive sync
        // can drop to the real frame rate (passthrough).
        PacingPolicy::VrrPassthrough => activity == PresentActivity::UiIdle,
        // UiIdle stall + GameActive SoftFifo holds (spare vblank fill).
        PacingPolicy::FixedVsyncLocked => {
            activity == PresentActivity::UiIdle || wants_fixed_hold_cadence(instance)
        }
    }
}

/// VRR GameActive: host must not swap unless the primary nest buffer advanced.
/// X11 expose / overlay-only wakes would otherwise free-run at panel max and
/// defeat passthrough (gamescope FPS pegged while the game sits at 40–50).
#[cfg(target_os = "linux")]
pub fn vrr_requires_primary_damage(instance: &WindowInstance) -> bool {
    instance.pacing_policy == PacingPolicy::VrrPassthrough
        && present_activity(instance) == PresentActivity::GameActive
}

#[cfg(target_os = "linux")]
pub fn primary_has_unpresented_frame(instance: &WindowInstance) -> bool {
    let Some(id) = instance.primary_game_pane.as_ref() else {
        return false;
    };
    let Some(pane) = instance.panes.get(id) else {
        return false;
    };
    pane.frame_seq != pane.last_presented_seq
}

#[cfg(target_os = "linux")]
pub fn nest_game_driven_present(instance: &WindowInstance) -> bool {
    instance.nested_compositor.is_some()
        && instance.game_mode
        && present_activity(instance) == PresentActivity::GameActive
}

#[cfg(target_os = "linux")]
pub fn policy_label(policy: PacingPolicy) -> &'static str {
    match policy {
        PacingPolicy::VrrPassthrough => "VrrPassthrough",
        PacingPolicy::FixedVsyncLocked => "FixedVsyncLocked",
    }
}

/// Absolute CLOCK_MONOTONIC timestamp (ns). Same epoch as wp_presentation / DRM UST.
#[cfg(target_os = "linux")]
pub fn clock_monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64).saturating_mul(1_000_000_000) + ts.tv_nsec as u64
}

#[cfg(target_os = "linux")]
fn clock_nanosleep_abs(deadline_ns: u64) {
    let ts = libc::timespec {
        tv_sec: (deadline_ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (deadline_ns % 1_000_000_000) as libc::c_long,
    };
    unsafe {
        // TIMER_ABSTIME — ignore EINTR; a short early wake just means a slightly
        // longer spin into the deadline on the next check (we only sleep once).
        let _ = libc::clock_nanosleep(
            libc::CLOCK_MONOTONIC,
            libc::TIMER_ABSTIME,
            &ts,
            std::ptr::null_mut(),
        );
    }
}

/// Target lead time before `next_deadline` at which we issue `eglSwapBuffers`
/// so the DMA-BUF finishes and lands cleanly *before* outer Gamescope's
/// `CVBlankTimer` ~2.5–3.0 ms red zone.
#[cfg(target_os = "linux")]
pub const SWAP_LEAD_NS: u64 = 3_500_000; // 3.5 ms

/// Refresh-rate-adaptive swap lead so high-refresh panels (120/144/240 Hz)
/// keep proportional margin without exceeding 1/3 of the refresh period.
pub fn compute_swap_lead_ns(period_ns: u64) -> u64 {
    let min_lead = 1_000_000u64.min(period_ns / 2);
    SWAP_LEAD_NS.min(period_ns / 3).max(min_lead)
}

/// Minimum SoftFifo budget (ms) required to run Servo/HUD paint on a game-driven
/// present. Below this we composite the last overlay FBOs and keep `needs_repaint`
/// so a later tick (or UiIdle) can catch up without blowing the gate.
pub const OVERLAY_PAINT_MIN_BUDGET_MS: f32 = 4.0;

/// Maximum duration (ms) a visible Servo overlay paint may be deferred post-swap
/// before forcing a catch-up paint so steady HUD updates (e.g. 4 Hz telemetry) cannot starve.
pub const POST_SWAP_OVERLAY_MAX_DEFER_MS: u64 = 100;

/// Minimum remaining SoftFifo budget (ms) to opportunistically paint a visible Servo
/// overlay post-swap, scaled to 25% of the refresh period and capped at 4.0 ms.
pub fn compute_post_swap_overlay_min_budget_ms(refresh_rate_millihertz: u32) -> f32 {
    let period_ms = 1_000_000.0 / refresh_rate_millihertz.max(1) as f32;
    (period_ms * 0.25).min(OVERLAY_PAINT_MIN_BUDGET_MS)
}

/// Next SoftFifo sleep-until (CLOCK_MONOTONIC ns) published for overlay budgeting.
#[cfg(target_os = "linux")]
static SOFT_FIFO_NEXT_GATE_NS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static SOFT_FIFO_GATE_ARMED: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "linux")]
pub fn clear_soft_fifo_gate_publish() {
    SOFT_FIFO_GATE_ARMED.store(0, Ordering::Release);
}

/// Milliseconds remaining until SoftFifo would sleep/submit. `Some(0)` = already late.
#[cfg(target_os = "linux")]
pub fn soft_fifo_budget_ms() -> Option<f32> {
    if SOFT_FIFO_GATE_ARMED.load(Ordering::Acquire) == 0 {
        return None;
    }
    let until = SOFT_FIFO_NEXT_GATE_NS.load(Ordering::Acquire);
    if until == 0 {
        return None;
    }
    let now = clock_monotonic_ns();
    if until <= now {
        Some(0.0)
    } else {
        Some((until - now) as f32 / 1_000_000.0)
    }
}

/// Wall `Instant` for winit `WaitUntil` aligned to the SoftFifo gate.
/// Keeps the host event loop awake for DeviceEvent mouse between presents.
#[cfg(target_os = "linux")]
pub fn soft_fifo_gate_instant() -> Option<std::time::Instant> {
    if SOFT_FIFO_GATE_ARMED.load(Ordering::Acquire) == 0 {
        return None;
    }
    let until = SOFT_FIFO_NEXT_GATE_NS.load(Ordering::Acquire);
    if until == 0 {
        return None;
    }
    let now = clock_monotonic_ns();
    if until <= now {
        return Some(std::time::Instant::now());
    }
    Some(std::time::Instant::now() + Duration::from_nanos(until - now))
}

/// Upcoming composite deadline (`CLOCK_MONOTONIC` ns) derived from the armed
/// SoftFifo swap gate minus `predicted_draw_ms()`.
#[cfg(target_os = "linux")]
pub fn soft_fifo_next_composite_ns() -> Option<u64> {
    if SOFT_FIFO_GATE_ARMED.load(Ordering::Acquire) == 0 {
        return None;
    }
    let gate_ns = SOFT_FIFO_NEXT_GATE_NS.load(Ordering::Acquire);
    if gate_ns == 0 {
        return None;
    }
    let draw_ns = (predicted_draw_ms() as f64 * 1_000_000.0).round() as u64;
    Some(gate_ns.saturating_sub(draw_ns))
}

/// Rolling composite times. A raw mean underestimates a spike and the frame
/// misses the 8.33ms slot. Wake from the wider of p95 and mean+1.5·σ.
#[cfg(target_os = "linux")]
struct DrawBudget {
    samples: std::collections::VecDeque<f32>,
}

#[cfg(target_os = "linux")]
fn draw_budget() -> &'static std::sync::Mutex<DrawBudget> {
    static BUDGET: std::sync::OnceLock<std::sync::Mutex<DrawBudget>> = std::sync::OnceLock::new();
    BUDGET.get_or_init(|| {
        std::sync::Mutex::new(DrawBudget {
            samples: std::collections::VecDeque::with_capacity(60),
        })
    })
}

#[cfg(target_os = "linux")]
pub fn note_composite_ms(ms: f32) {
    if !ms.is_finite() || ms < 0.0 {
        return;
    }
    let mut budget = draw_budget().lock().unwrap_or_else(|e| e.into_inner());
    if budget.samples.len() == 60 {
        budget.samples.pop_front();
    }
    budget.samples.push_back(ms);
}

/// Milliseconds to reserve before the swap gate. Floor 1.5ms, cap 12ms.
#[cfg(target_os = "linux")]
pub fn predicted_draw_ms() -> f32 {
    let budget = draw_budget().lock().unwrap_or_else(|e| e.into_inner());
    if budget.samples.is_empty() {
        return 2.0;
    }
    let n = budget.samples.len() as f32;
    let mean = budget.samples.iter().sum::<f32>() / n;
    let var = budget
        .samples
        .iter()
        .map(|s| {
            let d = *s - mean;
            d * d
        })
        .sum::<f32>()
        / n;
    let widened = mean + 1.5 * var.sqrt();
    let mut sorted: Vec<f32> = budget.samples.iter().copied().collect();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() - 1) as f32 * 0.95).round() as usize;
    let p95 = sorted[idx.min(sorted.len() - 1)];
    widened.max(p95).clamp(1.5, 12.0)
}

/// Start composite this long before the swap gate, so FSR finishes inside the slot.
/// Matches `soft_fifo_composite_instant()` (`gate - predicted_draw_ms()`) so we don't
/// composite 3ms early only to defer and re-enter at the gate.
#[cfg(target_os = "linux")]
pub fn soft_fifo_composite_due() -> bool {
    match soft_fifo_budget_ms() {
        None => true,
        Some(ms) => ms <= predicted_draw_ms().max(SOFT_FIFO_INLINE_WAIT_MS),
    }
}

/// Wall time to wake the event loop so composite can finish before the gate.
#[cfg(target_os = "linux")]
pub fn soft_fifo_composite_instant() -> Option<std::time::Instant> {
    let gate = soft_fifo_gate_instant()?;
    let reserve = Duration::from_secs_f32(predicted_draw_ms() / 1000.0);
    Some(gate.checked_sub(reserve).unwrap_or_else(std::time::Instant::now))
}

/// SoftFifo gate is due (or within the inline phase-polish window).
/// Used by `about_to_wait` so DeviceEvent wakes only re-arm `WaitUntil` and do
/// **not** `request_redraw` / present early.
#[cfg(target_os = "linux")]
pub fn soft_fifo_gate_due() -> bool {
    match soft_fifo_budget_ms() {
        None => true, // unarmed — allow a present to start the grid
        Some(ms) => ms <= SOFT_FIFO_INLINE_WAIT_MS,
    }
}

/// Max in-thread sleep inside present (phase polish only). Longer waits use WaitUntil.
#[cfg(target_os = "linux")]
pub const SOFT_FIFO_INLINE_WAIT_MS: f32 = 1.5;

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
pub enum SoftFifoWait {
    /// Gate reached — caller may swap (after optional micro-sleep already done).
    Ready { gate_ms: f32 },
    /// Still early — skip swap; `about_to_wait` holds `WaitUntil(gate)`.
    Deferred { remaining_ms: f32 },
    /// Composite finished after this deadline. Do not submit a late flip.
    /// The deadline is already armed for the next vblank.
    Missed,
}

/// Game-driven SoftFifo: optionally skip Servo overlay paint when the gate is
/// still approaching (budget thin but not yet the present slot).
///
/// Once [`soft_fifo_gate_due`] is true this RedrawRequested *is* the present
/// slot — never defer here. The old `budget < 4ms` check starved HUD/shell
/// forever (due window is ≤1.5 ms, so every real present skipped Servo; F12
/// chrome and perf-hud froze until a rare UiIdle catch-up).
///
/// Overlay input mode (`!game_mode`) never defers — atrium shell/plugin UI must
/// paint on the next redraw or D-pad/toggles sit 1–2s behind the action while
/// the nest game is still `GameActive` underneath.
#[cfg(target_os = "linux")]
pub fn should_defer_overlay_servo_paint(instance: &WindowInstance) -> bool {
    if !instance.game_mode {
        return false;
    }
    if !fixed_software_fifo(instance) {
        return false;
    }
    if present_activity(instance) != PresentActivity::GameActive {
        return false;
    }
    // Present slot — paint overlays (shell opacity, HUD) with the flip.
    if soft_fifo_gate_due() {
        return false;
    }
    match soft_fifo_budget_ms() {
        Some(ms) => ms < OVERLAY_PAINT_MIN_BUDGET_MS,
        None => false,
    }
}

/// Guard B: piggyback Servo/HUD frames on the next game present instead of
/// waking an overlay-only redraw. Only while the user is in game input mode —
/// overlay/edit must wake immediately even if the nest is still committing.
#[cfg(target_os = "linux")]
pub fn defer_overlay_servo_wake(instance: &WindowInstance) -> bool {
    instance.game_mode
        && instance.nested_compositor.is_some()
        && present_activity(instance) == PresentActivity::GameActive
}

/// Phase-locked software FIFO for Fixed + interval 0 (gamescope).
///
/// Absolute `next_deadline` grid + optional CRTC presentation feedback PLL.
/// Sleeping relative to post-swap completion free-runs at ~17.0 ms on a 16.67 ms
/// panel (~1.2 phase slips/sec); this pacer does not accumulate that jitter.
#[cfg(target_os = "linux")]
pub struct SoftFifoPacer {
    pub next_deadline_ns: u64,
    pub period_ns: u64,
    pub swap_lead_ns: u64,
    /// Last signed phase error applied (ns), for diag.
    pub last_phase_err_ns: i64,
    pub phase_slips: u64,
}

#[cfg(target_os = "linux")]
impl SoftFifoPacer {
    pub fn new(period_ns: u64) -> Self {
        let period_ns = period_ns.max(1_000_000); // ≥1 ms
        Self {
            next_deadline_ns: 0,
            period_ns,
            swap_lead_ns: compute_swap_lead_ns(period_ns),
            last_phase_err_ns: 0,
            phase_slips: 0,
        }
    }

    pub fn set_period_ns(&mut self, period_ns: u64) {
        let period_ns = period_ns.max(1_000_000);
        if self.period_ns != period_ns {
            self.period_ns = period_ns;
            self.swap_lead_ns = compute_swap_lead_ns(period_ns);
        }
    }

    fn publish_next_gate(&self) {
        if self.next_deadline_ns == 0 {
            clear_soft_fifo_gate_publish();
            return;
        }
        let sleep_until = self.next_deadline_ns.saturating_sub(self.swap_lead_ns);
        SOFT_FIFO_NEXT_GATE_NS.store(sleep_until, Ordering::Release);
        SOFT_FIFO_GATE_ARMED.store(1, Ordering::Release);
    }

    /// Gate check for SoftFifo present.
    ///
    /// - Due / late → [`SoftFifoWait::Ready`] (optional ≤1.5 ms phase polish sleep).
    /// - Early by more than that → [`SoftFifoWait::Deferred`] — **do not swap**.
    ///   `about_to_wait` parks on `WaitUntil` so DeviceEvents flow without
    ///   free-running presents (the old 2 ms-cap-then-flip path hit 300+ Hz).
    pub fn wait_for_swap_slot(&mut self) -> SoftFifoWait {
        let now = clock_monotonic_ns();
        if self.next_deadline_ns == 0 {
            // First frame: aim one period ahead so we don't immediately miss.
            self.next_deadline_ns = now.saturating_add(self.period_ns);
            self.publish_next_gate();
            return SoftFifoWait::Ready { gate_ms: 0.0 };
        }
        let sleep_until = self.next_deadline_ns.saturating_sub(self.swap_lead_ns);
        self.publish_next_gate();
        // Past the deadline: a flip now lands in the next scan and the pacer
        // then skips another period (the 8.33/16.67 mix). Hold this image.
        const LATE_SLACK_NS: u64 = 400_000;
        if now > self.next_deadline_ns.saturating_add(LATE_SLACK_NS) {
            self.arm_next_deadline(now);
            return SoftFifoWait::Missed;
        }
        if sleep_until <= now {
            return SoftFifoWait::Ready { gate_ms: 0.0 };
        }
        let remaining_ns = sleep_until - now;
        let remaining_ms = remaining_ns as f32 / 1_000_000.0;
        let max_inline_ns = (SOFT_FIFO_INLINE_WAIT_MS * 1_000_000.0) as u64;
        if remaining_ns > max_inline_ns {
            return SoftFifoWait::Deferred { remaining_ms };
        }
        clock_nanosleep_abs(sleep_until);
        SoftFifoWait::Ready {
            gate_ms: remaining_ms,
        }
    }

    fn arm_next_deadline(&mut self, now: u64) {
        if self.next_deadline_ns == 0 {
            self.next_deadline_ns = now.saturating_add(self.period_ns);
        }
        while self.next_deadline_ns <= now {
            self.next_deadline_ns = self.next_deadline_ns.saturating_add(self.period_ns);
            self.phase_slips = self.phase_slips.saturating_add(1);
        }
        self.publish_next_gate();
    }

    /// Advance the absolute grid after swap. Snap forward on overrun (no burst catch-up).
    pub fn advance_after_swap(&mut self, post_swap_ns: u64) {
        if self.next_deadline_ns == 0 {
            self.next_deadline_ns = post_swap_ns.saturating_add(self.period_ns);
            self.publish_next_gate();
            return;
        }
        self.next_deadline_ns = self.next_deadline_ns.saturating_add(self.period_ns);
        if self.next_deadline_ns <= post_swap_ns {
            let behind = post_swap_ns - self.next_deadline_ns;
            let missed = behind / self.period_ns + 1;
            self.next_deadline_ns = self.next_deadline_ns.saturating_add(missed * self.period_ns);
            self.phase_slips = self.phase_slips.saturating_add(missed);
        }
        self.publish_next_gate();
    }

    /// Adopt CRTC `refresh_ns` when non-zero (fixes 59.94 vs 60.00 crystal skew).
    pub fn adopt_refresh_ns(&mut self, refresh_ns: u64) {
        if refresh_ns >= 1_000_000 && refresh_ns <= 100_000_000 {
            self.set_period_ns(refresh_ns);
        }
    }

    /// Low-gain PLL nudge from a presentation timestamp (wp_presentation or DRM UST).
    /// `t_presented_ns` is CLOCK_MONOTONIC absolute.
    pub fn apply_presented(&mut self, t_presented_ns: u64, refresh_ns: u64) {
        if refresh_ns > 0 {
            self.adopt_refresh_ns(refresh_ns);
        }
        if self.next_deadline_ns == 0 || self.period_ns == 0 {
            return;
        }
        let period = self.period_ns as i64;
        let raw = (t_presented_ns as i64).wrapping_sub(self.next_deadline_ns as i64) % period;
        let phase_err = if raw > period / 2 {
            raw - period
        } else if raw < -(period / 2) {
            raw + period
        } else {
            raw
        };
        self.last_phase_err_ns = phase_err;
        // Fast acquisition when > 1 ms off, smooth 6.25%/frame lock once converged.
        let divisor = if phase_err.abs() > 1_000_000 { 8 } else { 16 };
        let nudge = phase_err / divisor;
        if nudge != 0 {
            let next = self.next_deadline_ns as i64 + nudge;
            self.next_deadline_ns = if next < 0 { 0 } else { next as u64 };
            self.publish_next_gate();
        }
    }
}

/// Per-frame stage wall times (ms) for pacing-anomaly breakdown.
///
/// - `poll_ms`: RedrawRequested entry → servo paint (layout/gutter/sync)
/// - `servo_ms`: webview.paint + remote SHM consume
/// - `draw_ms`: scene composite + blit (excludes soft-fifo gate + swap)
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameStageMs {
    pub poll_ms: f32,
    pub servo_ms: f32,
    pub draw_ms: f32,
}

/// Stash stages from RedrawRequested; consumed once at `atrium_host_present`.
#[cfg(target_os = "linux")]
std::thread_local! {
    static FRAME_STAGES: std::cell::Cell<FrameStageMs> = const { std::cell::Cell::new(FrameStageMs {
        poll_ms: 0.0,
        servo_ms: 0.0,
        draw_ms: 0.0,
    }) };
}

#[cfg(target_os = "linux")]
pub fn set_frame_stages(stages: FrameStageMs) {
    FRAME_STAGES.with(|c| c.set(stages));
}

#[cfg(target_os = "linux")]
pub fn bump_frame_draw_ms(extra_ms: f32) {
    FRAME_STAGES.with(|c| {
        let mut s = c.get();
        s.draw_ms += extra_ms;
        c.set(s);
    });
}

#[cfg(target_os = "linux")]
pub fn take_frame_stages() -> FrameStageMs {
    FRAME_STAGES.with(|c| c.replace(FrameStageMs::default()))
}

/// Window counters for present-path classification (reset every pacing-summary).
#[cfg(target_os = "linux")]
static DIAG_HOLD_PRESENTS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static DIAG_VRR_PRIMARY_PRESENTS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static DIAG_VRR_SKIPS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static DIAG_SKIP_LOGGED: AtomicU64 = AtomicU64::new(0);

/// Three-clock snapshot for pacing-summary / clocks lines.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Default)]
pub struct PresentClockSnap {
    pub ingest_fps: f32,
    pub present_fps: f32,
    pub commits_per_swap: f32,
    pub refresh_hz: f32,
}

#[cfg(target_os = "linux")]
pub fn note_hold_present() {
    DIAG_HOLD_PRESENTS.fetch_add(1, Ordering::Relaxed);
}

#[cfg(target_os = "linux")]
pub fn note_vrr_primary_present() {
    DIAG_VRR_PRIMARY_PRESENTS.fetch_add(1, Ordering::Relaxed);
}

/// RedrawRequested that did not swap under VRR GameActive (no primary damage).
#[cfg(target_os = "linux")]
pub fn note_vrr_skip_present() -> Option<&'static str> {
    let n = DIAG_VRR_SKIPS.fetch_add(1, Ordering::Relaxed) + 1;
    let logged = DIAG_SKIP_LOGGED.fetch_add(1, Ordering::Relaxed);
    if logged < 8 || n % 120 == 0 {
        Some("pacing-vrr-skip (no primary damage — correct for passthrough)")
    } else {
        None
    }
}

/// Hot-path pacing telemetry: in-memory percentiles + anomaly lines only.
#[cfg(target_os = "linux")]
pub struct PacingDiag {
    samples: Vec<f32>,
    phase_errs_ms: Vec<f32>,
    frames: u64,
    phase_slips: u64,
    anomalies: u64,
    /// Window counters (reset every 120-frame summary).
    gate_sleeps: u64,
    gate_lates: u64,
    drm_ok: u64,
    drm_fail: u64,
    pll_applies: u64,
    last_policy: &'static str,
    last_activity: &'static str,
    last_soft_fifo: bool,
    last_clocks: PresentClockSnap,
}

#[cfg(target_os = "linux")]
impl PacingDiag {
    pub fn new() -> Self {
        Self {
            samples: Vec::with_capacity(120),
            phase_errs_ms: Vec::with_capacity(120),
            frames: 0,
            phase_slips: 0,
            anomalies: 0,
            gate_sleeps: 0,
            gate_lates: 0,
            drm_ok: 0,
            drm_fail: 0,
            pll_applies: 0,
            last_policy: "?",
            last_activity: "?",
            last_soft_fifo: false,
            last_clocks: PresentClockSnap::default(),
        }
    }

    fn percentile(sorted: &[f32], p: f32) -> f32 {
        if sorted.is_empty() {
            return 0.0;
        }
        let idx = ((p / 100.0) * (sorted.len() - 1) as f32).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    /// Record one present. Returns a log line when a summary or anomaly should flush.
    ///
    /// Under FixedVsyncLocked, `swap_ms ≈ 13` on 60 Hz is healthy vsync wait — not a stall.
    /// Anomalies are real misses only: swap/dt past ~1.15× period, or SoftFifo phase slips.
    /// (`gate==0` alone is tracked in the summary — it is not an anomaly by itself.)
    pub fn observe(
        &mut self,
        present_dt_ms: f32,
        swap_ms: f32,
        gate_ms: f32,
        phase_err_ms: f32,
        phase_slips_total: u64,
        period_ms: f32,
        stages: FrameStageMs,
        soft_fifo: bool,
        drm_sample_ok: bool,
        pll_applied: bool,
        policy: &'static str,
        activity: &'static str,
        clocks: PresentClockSnap,
    ) -> Option<String> {
        self.frames = self.frames.saturating_add(1);
        self.samples.push(present_dt_ms);
        self.phase_errs_ms.push(phase_err_ms.abs());
        self.last_policy = policy;
        self.last_activity = activity;
        self.last_soft_fifo = soft_fifo;
        self.last_clocks = clocks;
        let slips_delta = phase_slips_total.saturating_sub(self.phase_slips);
        self.phase_slips = phase_slips_total;

        if soft_fifo {
            if gate_ms > 0.0 {
                self.gate_sleeps = self.gate_sleeps.saturating_add(1);
            } else {
                self.gate_lates = self.gate_lates.saturating_add(1);
            }
            if drm_sample_ok {
                self.drm_ok = self.drm_ok.saturating_add(1);
            } else {
                self.drm_fail = self.drm_fail.saturating_add(1);
            }
            if pll_applied {
                self.pll_applies = self.pll_applies.saturating_add(1);
            }
        }

        let miss_thresh = period_ms * 1.15;
        let anomaly =
            swap_ms > miss_thresh || present_dt_ms > miss_thresh || slips_delta > 0;
        let mut out = None;
        if anomaly {
            self.anomalies = self.anomalies.saturating_add(1);
            out = Some(format!(
                "pacing-anomaly #{n} dt={present_dt_ms:.2}ms swap={swap_ms:.2}ms gate={gate_ms:.2}ms phase_err={phase_err_ms:.2}ms slips=+{slips_delta} poll={poll:.2}ms servo={servo:.2}ms draw={draw:.2}ms policy={policy} act={activity}",
                n = self.frames,
                poll = stages.poll_ms,
                servo = stages.servo_ms,
                draw = stages.draw_ms,
            ));
        }

        // ~2s at 60 Hz — fast enough to compare ingest vs host vs panel OSD.
        if self.samples.len() >= 120 {
            let window = self.samples.len() as u64;
            let mut sorted = self.samples.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mut pe = self.phase_errs_ms.clone();
            pe.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let hold = DIAG_HOLD_PRESENTS.swap(0, Ordering::Relaxed);
            let vrr_pri = DIAG_VRR_PRIMARY_PRESENTS.swap(0, Ordering::Relaxed);
            let vrr_skip = DIAG_VRR_SKIPS.swap(0, Ordering::Relaxed);
            let c = self.last_clocks;
            let host_hz = if present_dt_ms > 0.0 {
                // window median host present rate from dt_p50
                1000.0 / Self::percentile(&sorted, 50.0).max(0.001)
            } else {
                c.present_fps
            };
            let summary = format!(
                "pacing-summary frames={} policy={} act={} soft_fifo={} refresh={:.1}Hz \
                 ingest={:.1}fps host={:.1}fps (dt_p50→{:.1}) cps={:.2} \
                 period={period_ms:.2}ms dt_p50={:.2} p95={:.2} p99={:.2} phase_abs_p95={:.2}ms \
                 slips={} anomalies={} gate_sleep={}/{} gate_late={} drm_ok={} drm_fail={} pll={} \
                 hold={} vrr_pri={} vrr_skip={}",
                self.frames,
                self.last_policy,
                self.last_activity,
                self.last_soft_fifo,
                c.refresh_hz,
                c.ingest_fps,
                c.present_fps,
                host_hz,
                c.commits_per_swap,
                Self::percentile(&sorted, 50.0),
                Self::percentile(&sorted, 95.0),
                Self::percentile(&sorted, 99.0),
                Self::percentile(&pe, 95.0),
                self.phase_slips,
                self.anomalies,
                self.gate_sleeps,
                window,
                self.gate_lates,
                self.drm_ok,
                self.drm_fail,
                self.pll_applies,
                hold,
                vrr_pri,
                vrr_skip,
            );
            self.samples.clear();
            self.phase_errs_ms.clear();
            self.anomalies = 0;
            self.gate_sleeps = 0;
            self.gate_lates = 0;
            self.drm_ok = 0;
            self.drm_fail = 0;
            self.pll_applies = 0;
            // Prefer summary; anomaly already logged this frame if any.
            out = Some(match out {
                Some(a) => format!("{a} | {summary}"),
                None => summary,
            });
        }
        out
    }
}

#[cfg(target_os = "linux")]
pub fn activity_label(activity: PresentActivity) -> &'static str {
    match activity {
        PresentActivity::GameActive => "GameActive",
        PresentActivity::UiIdle => "UiIdle",
    }
}

#[cfg(target_os = "linux")]
pub fn jit_frame_done_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("ATRIUM_JIT_FRAMEDONE").as_deref(),
            Ok("0") | Ok("false")
        )
    })
}

#[cfg(target_os = "linux")]
pub const JIT_SAFETY_MARGIN_NS: u64 = 2_000_000;
#[cfg(target_os = "linux")]
pub const JIT_MIN_BUDGET_NS: u64 = 3_000_000;
#[cfg(target_os = "linux")]
pub const JIT_MISS_BACKOFF_FRAMES: u32 = 8;

/// Estimates game frame render-to-commit time (`T_game`) to delay `wl_callback.done`
/// just-in-time under Fixed VSync so input sampling lands right before the next composite.
#[cfg(target_os = "linux")]
pub struct JitFrameDoneEstimator {
    pub last_frame_done_ns: u64,
    pub awaiting_first_commit: bool,
    pub commits_since_frame_done: u32,
    pub mailbox_free_running: bool,
    pub ema_render_ns: f64,
    pub samples_ns: std::collections::VecDeque<u64>,
    pub backoff_frames: u32,
    pub last_jit_delay_ns: u64,
}

#[cfg(target_os = "linux")]
impl JitFrameDoneEstimator {
    pub fn new() -> Self {
        Self {
            last_frame_done_ns: 0,
            awaiting_first_commit: false,
            commits_since_frame_done: 0,
            mailbox_free_running: false,
            ema_render_ns: 0.0,
            samples_ns: std::collections::VecDeque::with_capacity(30),
            backoff_frames: 0,
            last_jit_delay_ns: 0,
        }
    }

    pub fn note_frame_done_sent(&mut self, sent_ns: u64) {
        if self.last_frame_done_ns != 0 && self.commits_since_frame_done <= 1 {
            self.mailbox_free_running = false;
        }
        self.last_frame_done_ns = sent_ns;
        self.awaiting_first_commit = true;
        self.commits_since_frame_done = 0;
    }

    pub fn note_commit_ready(&mut self, ready_ns: u64, period_ns: u64) {
        self.commits_since_frame_done = self.commits_since_frame_done.saturating_add(1);
        if self.commits_since_frame_done >= 2 {
            self.mailbox_free_running = true;
            return;
        }
        if !self.awaiting_first_commit {
            return;
        }
        self.awaiting_first_commit = false;
        if self.last_frame_done_ns == 0 || ready_ns <= self.last_frame_done_ns || period_ns == 0 {
            return;
        }
        let dt = ready_ns - self.last_frame_done_ns;
        // Reject sub-1ms already-in-flight commits and >3-period outliers.
        if dt < 1_000_000 || dt > period_ns.saturating_mul(3) {
            return;
        }
        if self.ema_render_ns == 0.0 {
            self.ema_render_ns = dt as f64;
        } else {
            self.ema_render_ns = self.ema_render_ns * 0.875 + (dt as f64) * 0.125;
        }
        if self.samples_ns.len() == 30 {
            self.samples_ns.pop_front();
        }
        self.samples_ns.push_back(dt);
    }

    pub fn note_vblank_miss(&mut self) {
        self.backoff_frames = JIT_MISS_BACKOFF_FRAMES;
    }

    pub fn p95_render_ns(&self) -> u64 {
        if self.samples_ns.is_empty() {
            return 0;
        }
        let mut sorted: Vec<u64> = self.samples_ns.iter().copied().collect();
        sorted.sort_unstable();
        let idx = ((sorted.len() - 1) as f32 * 0.95).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    pub fn compute_release_ns(
        &mut self,
        now_ns: u64,
        next_composite_ns: Option<u64>,
        period_ns: u64,
        enabled: bool,
    ) -> u64 {
        if !enabled || period_ns == 0 || self.mailbox_free_running {
            self.last_jit_delay_ns = 0;
            return now_ns;
        }
        let Some(comp_ns) = next_composite_ns else {
            self.last_jit_delay_ns = 0;
            return now_ns;
        };
        if self.backoff_frames > 0 {
            self.backoff_frames -= 1;
            self.last_jit_delay_ns = 0;
            return now_ns;
        }
        if self.samples_ns.is_empty() {
            self.last_jit_delay_ns = 0;
            return now_ns;
        }
        let p95 = self.p95_render_ns();
        let need_ns = ((self.ema_render_ns * 1.25) as u64)
            .max(p95)
            .saturating_add(JIT_SAFETY_MARGIN_NS)
            .max(JIT_MIN_BUDGET_NS);
        if need_ns >= (period_ns.saturating_mul(4)) / 5 {
            self.last_jit_delay_ns = 0;
            return now_ns;
        }
        let max_release = comp_ns.saturating_sub(JIT_MIN_BUDGET_NS).max(now_ns);
        let raw_target = comp_ns.saturating_sub(need_ns);
        let target = raw_target.clamp(now_ns, max_release);
        self.last_jit_delay_ns = target.saturating_sub(now_ns);
        target
    }
}

#[cfg(target_os = "linux")]
fn jit_estimator() -> &'static std::sync::Mutex<JitFrameDoneEstimator> {
    static EST: std::sync::OnceLock<std::sync::Mutex<JitFrameDoneEstimator>> =
        std::sync::OnceLock::new();
    EST.get_or_init(|| std::sync::Mutex::new(JitFrameDoneEstimator::new()))
}

#[cfg(target_os = "linux")]
pub fn note_frame_done_sent(sent_ns: u64) {
    if let Ok(mut guard) = jit_estimator().lock() {
        guard.note_frame_done_sent(sent_ns);
    }
}

#[cfg(target_os = "linux")]
pub fn note_primary_commit_ready(ready_ns: u64, period_ns: u64) {
    if let Ok(mut guard) = jit_estimator().lock() {
        guard.note_commit_ready(ready_ns, period_ns);
    }
}

#[cfg(target_os = "linux")]
pub fn note_jit_vblank_miss() {
    if let Ok(mut guard) = jit_estimator().lock() {
        guard.note_vblank_miss();
    }
}

#[cfg(target_os = "linux")]
pub fn last_jit_delay_ns() -> u64 {
    jit_estimator()
        .lock()
        .map(|g| g.last_jit_delay_ns)
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
pub fn compute_frame_done_release_ns(instance: &WindowInstance) -> u64 {
    let now_ns = clock_monotonic_ns();
    let enabled = jit_frame_done_enabled()
        && soft_fifo_enforced(instance)
        && present_activity(instance) == PresentActivity::GameActive;
    let mhz = instance.refresh_rate_millihertz.max(1);
    let period_ns = 1_000_000_000_000u64 / mhz as u64;
    let next_comp_ns = soft_fifo_next_composite_ns();
    jit_estimator()
        .lock()
        .map(|mut g| g.compute_release_ns(now_ns, next_comp_ns, period_ns, enabled))
        .unwrap_or(now_ns)
}

#[cfg(target_os = "linux")]
static INPUT_DIAG_HW_EVDEV: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static INPUT_DIAG_HW_X11: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static INPUT_DIAG_DRAINS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static INPUT_DIAG_FD_DRAINS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static INPUT_DIAG_FD_AGE_SUM_US: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static INPUT_DIAG_LAST_LOG_NS: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "linux")]
pub fn input_diag_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("ATRIUM_INPUT_DIAG").is_some())
}

#[cfg(target_os = "linux")]
pub fn note_input_hw_sample(from_evdev: bool) {
    if !input_diag_enabled() {
        return;
    }
    if from_evdev {
        INPUT_DIAG_HW_EVDEV.fetch_add(1, Ordering::Relaxed);
    } else {
        INPUT_DIAG_HW_X11.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(target_os = "linux")]
pub fn note_input_drain(
    _samples: u64,
    input_age_ns: Option<u64>,
    before_frame_done: bool,
    jit_delay_ns: u64,
) {
    if !input_diag_enabled() {
        return;
    }
    INPUT_DIAG_DRAINS.fetch_add(1, Ordering::Relaxed);
    if before_frame_done {
        if let Some(age_ns) = input_age_ns {
            INPUT_DIAG_FD_DRAINS.fetch_add(1, Ordering::Relaxed);
            INPUT_DIAG_FD_AGE_SUM_US.fetch_add(age_ns / 1_000, Ordering::Relaxed);
        }
    }
    let now_ns = clock_monotonic_ns();
    let prev = INPUT_DIAG_LAST_LOG_NS.load(Ordering::Relaxed);
    if prev == 0 {
        let _ = INPUT_DIAG_LAST_LOG_NS.compare_exchange(
            0,
            now_ns,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
        return;
    }
    let elapsed_ns = now_ns.saturating_sub(prev);
    if elapsed_ns < 1_000_000_000 {
        return;
    }
    if INPUT_DIAG_LAST_LOG_NS
        .compare_exchange(prev, now_ns, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let evdev_n = INPUT_DIAG_HW_EVDEV.swap(0, Ordering::Relaxed);
    let x11_n = INPUT_DIAG_HW_X11.swap(0, Ordering::Relaxed);
    let drains = INPUT_DIAG_DRAINS.swap(0, Ordering::Relaxed);
    let fd_drains = INPUT_DIAG_FD_DRAINS.swap(0, Ordering::Relaxed);
    let fd_age_us = INPUT_DIAG_FD_AGE_SUM_US.swap(0, Ordering::Relaxed);
    let elapsed_s = (elapsed_ns as f64 / 1_000_000_000.0).max(0.001);
    let hw_hz = ((evdev_n + x11_n) as f64) / elapsed_s;
    let src = if evdev_n >= x11_n && evdev_n > 0 {
        "evdev"
    } else if x11_n > 0 {
        "x11"
    } else if crate::evdev_mouse::is_supplying_mouse() {
        "evdev(idle)"
    } else {
        "x11(idle)"
    };
    let (ema_ms, p95_ms) = jit_estimator()
        .lock()
        .map(|g| (g.ema_render_ns / 1_000_000.0, g.p95_render_ns() as f64 / 1_000_000.0))
        .unwrap_or((0.0, 0.0));
    let avg_age_ms = if fd_drains > 0 {
        (fd_age_us as f64 / fd_drains as f64) / 1_000.0
    } else {
        0.0
    };
    let jit_ms = jit_delay_ns as f64 / 1_000_000.0;
    log::info!(
        "[lotus-input-diag] input_src={src} hw_hz={hw_hz:.0} drains={drains} t_game_ema={ema_ms:.2}ms t_game_p95={p95_ms:.2}ms jit_delay={jit_ms:.2}ms input_age_at_fd={avg_age_ms:.2}ms"
    );
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn soft_fifo_pacer_defers_early_and_detects_miss() {
        let period_ns = 16_666_667; // 60 Hz
        let mut pacer = SoftFifoPacer::new(period_ns);
        let now = clock_monotonic_ns();

        // Far ahead of the deadline (> SWAP_LEAD_NS + SOFT_FIFO_INLINE_WAIT_MS): Deferred.
        pacer.next_deadline_ns = now.saturating_add(10_000_000);
        assert!(matches!(
            pacer.wait_for_swap_slot(),
            SoftFifoWait::Deferred { .. }
        ));

        // Past the deadline + LATE_SLACK_NS: Missed, and deadline advances past `now`.
        pacer.next_deadline_ns = now.saturating_sub(2_000_000);
        assert!(matches!(pacer.wait_for_swap_slot(), SoftFifoWait::Missed));
        assert!(pacer.next_deadline_ns > now);
        assert!(pacer.phase_slips >= 1);
    }

    #[test]
    fn predicted_draw_ms_respects_floor_and_cap() {
        // Default or low samples must stay within [1.5, 12.0].
        note_composite_ms(0.2);
        let pred = predicted_draw_ms();
        assert!((1.5..=12.0).contains(&pred), "pred={pred}");
    }

    #[test]
    fn compute_swap_lead_scales_across_refresh_rates() {
        // 60 Hz (16.67ms) -> capped at 3.5 ms
        assert_eq!(compute_swap_lead_ns(16_666_667), 3_500_000);
        // 75 Hz (13.33ms) -> 3.5 ms
        assert_eq!(compute_swap_lead_ns(13_333_333), 3_500_000);
        // 90 Hz (11.11ms) -> 3.5 ms
        assert_eq!(compute_swap_lead_ns(11_111_111), 3_500_000);
        // 120 Hz (8.33ms) -> 1/3 of 8.33ms ≈ 2.78 ms
        assert_eq!(compute_swap_lead_ns(8_333_333), 8_333_333 / 3);
        // 144 Hz (6.94ms) -> 1/3 of 6.94ms ≈ 2.31 ms
        assert_eq!(compute_swap_lead_ns(6_944_444), 6_944_444 / 3);
        // 240 Hz (4.17ms) -> 1/3 of 4.17ms ≈ 1.39 ms
        assert_eq!(compute_swap_lead_ns(4_166_667), 4_166_667 / 3);
    }

    #[test]
    fn post_swap_overlay_min_budget_scales_across_refresh_rates() {
        assert!((compute_post_swap_overlay_min_budget_ms(60_000) - 4.0).abs() < 0.01);
        assert!((compute_post_swap_overlay_min_budget_ms(75_000) - (13.333_333 * 0.25)).abs() < 0.01);
        assert!((compute_post_swap_overlay_min_budget_ms(120_000) - (8.333_333 * 0.25)).abs() < 0.01);
        assert!((compute_post_swap_overlay_min_budget_ms(144_000) - (6.944_444 * 0.25)).abs() < 0.01);
    }

    #[test]
    fn pll_converges_five_ms_offset_within_forty_frames() {
        let period_ns = 16_666_667u64;
        let mut pacer = SoftFifoPacer::new(period_ns);
        let base_vblank = 1_000_000_000u64;
        // Seed pacer 5 ms late relative to hardware vblank.
        pacer.next_deadline_ns = base_vblank + 5_000_000;
        for i in 1..=40u64 {
            let vblank = base_vblank + i * period_ns;
            pacer.next_deadline_ns += period_ns;
            pacer.apply_presented(vblank, period_ns);
        }
        assert!(
            pacer.last_phase_err_ns.abs() < 200_000,
            "expected <0.2ms residual error, got {}ns",
            pacer.last_phase_err_ns
        );
    }

    #[test]
    fn jit_estimator_delays_fast_game_and_disables_for_heavy_or_vrr() {
        let period_ns = 16_666_667u64;
        let mut est = JitFrameDoneEstimator::new();
        let mut t = 1_000_000_000u64;
        for _ in 0..8 {
            est.note_frame_done_sent(t);
            est.note_commit_ready(t + 4_000_000, period_ns);
            t += period_ns;
        }
        let next_comp = t + 13_000_000;
        let rel = est.compute_release_ns(t, Some(next_comp), period_ns, true);
        let delay_ns = rel - t;
        assert!(
            (5_000_000..=10_000_000).contains(&delay_ns),
            "expected ~6-7ms JIT delay for 4ms game, got {}ns",
            delay_ns
        );

        // VRR / UiIdle -> immediate (delay == 0)
        assert_eq!(est.compute_release_ns(t, Some(next_comp), period_ns, false), t);

        // Missed vblank triggers immediate backoff for 8 frames.
        est.note_vblank_miss();
        for _ in 0..8 {
            assert_eq!(est.compute_release_ns(t, Some(next_comp), period_ns, true), t);
        }
        // Recovers after backoff expires.
        assert!(est.compute_release_ns(t, Some(next_comp), period_ns, true) > t);

        // Heavy game (14ms render @ 16.67ms period) -> delay == 0
        let mut heavy = JitFrameDoneEstimator::new();
        for _ in 0..8 {
            heavy.note_frame_done_sent(t);
            heavy.note_commit_ready(t + 14_000_000, period_ns);
            t += period_ns;
        }
        assert_eq!(
            heavy.compute_release_ns(t, Some(t + 13_000_000), period_ns, true),
            t
        );

        // Mailbox / uncapped bursts (>= 2 commits per FrameDone or <1ms in-flight) -> delay == 0
        let mut mailbox = JitFrameDoneEstimator::new();
        mailbox.note_frame_done_sent(t);
        mailbox.note_commit_ready(t + 400_000, period_ns); // <1ms in-flight ignored
        assert_eq!(mailbox.samples_ns.len(), 0);
        mailbox.note_commit_ready(t + 3_000_000, period_ns); // 2nd commit marks mailbox
        assert!(mailbox.mailbox_free_running);
        assert_eq!(
            mailbox.compute_release_ns(t, Some(t + 13_000_000), period_ns, true),
            t
        );
    }
}
