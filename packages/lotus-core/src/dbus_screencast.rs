//! Gamescope ScreenCast portal backend.
//!
//! Claims `org.freedesktop.impl.portal.desktop.atrium` and implements
//! `org.freedesktop.impl.portal.ScreenCast`. On Start(), asks Atrium to show a
//! top-level share picker (Game Mode has no GNOME/KDE chooser), waits for the
//! user, then returns Gamescope's PipeWire capture node.
//!
//! Node discovery uses `pw-dump` JSON (no libpipewire link).

use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use log::{error, info, warn};
use napi::threadsafe_function::{ErrorStrategy, ThreadsafeFunction, ThreadsafeFunctionCallMode};
use once_cell::sync::{Lazy, OnceCell};
use serde_json::Value as JsonValue;
use tokio::sync::oneshot;
use zbus::fdo;
use zbus::object_server::{ObjectServer, SignalEmitter};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{connection, interface};

const DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";
const SOURCE_MONITOR: u32 = 1;
const CURSOR_HIDDEN: u32 = 1;
const CURSOR_EMBEDDED: u32 = 2;
const RESPONSE_SUCCESS: u32 = 0;
const RESPONSE_CANCELLED: u32 = 1;
const RESPONSE_OTHER: u32 = 2;
const BACKOFF_START_MS: u64 = 250;
const BACKOFF_CAP_MS: u64 = 5_000;
const PICK_TIMEOUT: Duration = Duration::from_secs(120);
const MSG_TYPE_DATA: u8 = 0x02;

type HostIpcCallback =
    ThreadsafeFunction<(String, Vec<napi::bindgen_prelude::Buffer>), ErrorStrategy::Fatal>;

static HOST_CALLBACK: OnceCell<HostIpcCallback> = OnceCell::new();
static STARTED: AtomicBool = AtomicBool::new(false);
static PICK_SEQ: AtomicU64 = AtomicU64::new(1);
static WINDOW_ID: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));
static PENDING_PICKS: Lazy<Mutex<HashMap<String, oneshot::Sender<PickDecision>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
static ACTIVE_SESSIONS: Lazy<Mutex<HashSet<String>>> = Lazy::new(|| Mutex::new(HashSet::new()));

fn emit_screencast_state() {
    let active = ACTIVE_SESSIONS
        .lock()
        .map(|g| !g.is_empty())
        .unwrap_or(false);
    let payload = serde_json::json!({ "active": active });
    let ch = crate::nest_config::ipc_channel("screencast-state");
    let _ = send_host_ipc(&ch, payload);
}

pub fn set_host_callback(cb: HostIpcCallback) {
    let _ = HOST_CALLBACK.set(cb);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickDecision {
    ShareDisplay,
    Cancelled,
}

fn screencast_diag(msg: &str) {
    // Always hit stderr (→ atrium-host.log under Game Mode). info! can be
    // dropped if env_logger is not ready yet at App::new.
    eprintln!("[lotus-nest] screencast: {msg}");
    #[cfg(target_os = "linux")]
    crate::app::nest_host_diag_pub(&format!("screencast: {msg}"));
}

/// Start the ScreenCast backend once (Gamescope-*as-session* only).
/// Under GNOME/KDE we stay out of the way so their chooser handles share.
pub fn ensure_started(window_id: &str) {
    if !crate::app::should_own_screencast_pub() {
        screencast_diag(&format!(
            "skip claim (should_own=false) window={window_id} screencast_mode={:?} XDG_CURRENT_DESKTOP={:?}",
            crate::nest_config::get().screencast_mode,
            std::env::var_os("XDG_CURRENT_DESKTOP"),
        ));
        return;
    }
    {
        let mut wid = WINDOW_ID.lock().unwrap_or_else(|e| e.into_inner());
        *wid = Some(window_id.to_string());
    }
    if STARTED.swap(true, Ordering::SeqCst) {
        screencast_diag(&format!("already started window={window_id}"));
        return;
    }
    screencast_diag(&format!(
        "starting backend window={window_id} XDG_CURRENT_DESKTOP={:?}",
        std::env::var_os("XDG_CURRENT_DESKTOP")
    ));
    match thread::Builder::new()
        .name("lotus-dbus-screencast".into())
        .spawn(|| {
            // Multi-thread: XDP reads ScreenCast properties synchronously while
            // (re)starting. A current_thread runtime deadlocks if we also block
            // it on `systemctl try-restart` (proxy Get never completes → no
            // org.freedesktop.portal.ScreenCast on the bus).
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name("lotus-screencast-worker")
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    screencast_diag(&format!("runtime failed: {e}"));
                    error!("[lotus-nest] screencast runtime failed: {e}");
                    STARTED.store(false, Ordering::SeqCst);
                    return;
                }
            };
            rt.block_on(supervisor_loop());
            STARTED.store(false, Ordering::SeqCst);
        }) {
        Ok(_) => {}
        Err(e) => {
            screencast_diag(&format!("thread spawn failed: {e}"));
            STARTED.store(false, Ordering::SeqCst);
        }
    }
}

/// Resolve a pending share picker (from Atrium UI / NAPI).
pub fn resolve_pick(request_id: &str, accepted: bool) -> bool {
    let decision = if accepted {
        PickDecision::ShareDisplay
    } else {
        PickDecision::Cancelled
    };
    let sender = {
        let mut map = PENDING_PICKS.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(request_id)
    };
    match sender {
        Some(tx) => {
            let _ = tx.send(decision);
            info!(
                "[lotus-nest] screencast pick resolved id={request_id} accepted={accepted}"
            );
            true
        }
        None => {
            warn!("[lotus-nest] screencast pick: unknown id={request_id}");
            false
        }
    }
}

async fn supervisor_loop() {
    let mut backoff_ms = BACKOFF_START_MS;
    loop {
        match run_backend_once().await {
            Ok(()) => {
                warn!("[lotus-nest] screencast backend ended; reconnecting");
                backoff_ms = BACKOFF_START_MS;
            }
            Err(e) => {
                screencast_diag(&format!("backend error (will retry): {e}"));
                error!("[lotus-nest] screencast backend error (will retry): {e}");
            }
        }
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        backoff_ms = (backoff_ms.saturating_mul(2)).min(BACKOFF_CAP_MS);
    }
}

async fn run_backend_once() -> zbus::Result<()> {
    let bus_name = crate::nest_config::portal_bus_name();
    screencast_diag("connecting session bus…");
    let _conn = connection::Builder::session()?
        .name(bus_name.as_str())?
        .serve_at(DESKTOP_PATH, ScreenCastBackend)?
        .build()
        .await?;

    screencast_diag(&format!("claimed {bus_name}"));
    info!("[lotus-nest] screencast: claimed {bus_name}");
    // XDP restart is owned solely by bin/atrium (atrium_bind_xdp_screencast).
    // Dual bash+Rust try-restart storms hit systemd start-limit and leave XDP
    // without ScreenCast. Stay on the bus and answer sync property Gets.
    screencast_diag("waiting for atrium bash to bind xdg-desktop-portal ScreenCast");
    std::future::pending::<()>().await;
    Ok(())
}

struct ScreenCastBackend;

#[interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl ScreenCastBackend {
    // Property names must match the portal XML exactly (incl. lowercase
    // `version`). zbus's default PascalCase turns `version` into `Version`,
    // which breaks GDBus Properties.Get("version") from xdg-desktop-portal.
    #[zbus(property(emits_changed_signal = "const"), name = "AvailableSourceTypes")]
    async fn available_source_types(&self) -> u32 {
        SOURCE_MONITOR
    }

    #[zbus(property(emits_changed_signal = "const"), name = "AvailableCursorModes")]
    async fn available_cursor_modes(&self) -> u32 {
        CURSOR_HIDDEN | CURSOR_EMBEDDED
    }

    #[zbus(property(emits_changed_signal = "const"), name = "version")]
    async fn version(&self) -> u32 {
        3
    }

    #[zbus(out_args("response", "results"))]
    async fn create_session(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: &str,
        _options: HashMap<String, Value<'_>>,
    ) -> fdo::Result<(u32, HashMap<String, Value<'_>>)> {
        register_request(server, &handle)
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        register_session(server, &session_handle)
            .await
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        screencast_diag(&format!(
            "CreateSession app={app_id} session={}",
            session_handle.as_str()
        ));
        info!(
            "[lotus-nest] screencast CreateSession app={app_id} session={}",
            session_handle.as_str()
        );
        Ok((RESPONSE_SUCCESS, HashMap::new()))
    }

    #[zbus(out_args("response", "results"))]
    async fn select_sources(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        handle: OwnedObjectPath,
        _session_handle: OwnedObjectPath,
        _app_id: &str,
        _options: HashMap<String, Value<'_>>,
    ) -> fdo::Result<(u32, HashMap<String, Value<'_>>)> {
        let _ = register_request(server, &handle).await;
        Ok((RESPONSE_SUCCESS, HashMap::new()))
    }

    #[zbus(out_args("response", "results"))]
    async fn start(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: &str,
        _parent_window: &str,
        _options: HashMap<String, Value<'_>>,
    ) -> fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        let _ = register_request(server, &handle).await;

        let request_id = format!(
            "sc-{}-{}",
            std::process::id(),
            PICK_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let (tx, rx) = oneshot::channel();
        {
            let mut map = PENDING_PICKS.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(request_id.clone(), tx);
        }

        screencast_diag(&format!(
            "Start: showing picker id={request_id} app={app_id}"
        ));
        info!(
            "[lotus-nest] screencast Start: showing picker id={request_id} app={app_id}"
        );
        emit_picker_request(&request_id, app_id);

        let decision = match tokio::time::timeout(PICK_TIMEOUT, rx).await {
            Ok(Ok(d)) => d,
            Ok(Err(_)) => {
                warn!("[lotus-nest] screencast Start: picker channel closed");
                PickDecision::Cancelled
            }
            Err(_) => {
                warn!("[lotus-nest] screencast Start: picker timed out");
                let mut map = PENDING_PICKS.lock().unwrap_or_else(|e| e.into_inner());
                map.remove(&request_id);
                PickDecision::Cancelled
            }
        };

        if decision != PickDecision::ShareDisplay {
            info!("[lotus-nest] screencast Start: cancelled id={request_id}");
            return Ok((RESPONSE_CANCELLED, HashMap::new()));
        }

        let node = match tokio::task::spawn_blocking(find_gamescope_node).await {
            Ok(n) => n,
            Err(e) => {
                error!("[lotus-nest] screencast Start: pw-dump task join failed: {e}");
                return Ok((RESPONSE_OTHER, HashMap::new()));
            }
        };

        let Some(node) = node else {
            warn!("[lotus-nest] screencast Start: no gamescope PipeWire Video/Source node");
            return Ok((RESPONSE_OTHER, HashMap::new()));
        };

        info!(
            "[lotus-nest] screencast Start: sharing node_id={} name={:?}",
            node.id, node.name
        );
        if let Ok(mut guard) = ACTIVE_SESSIONS.lock() {
            guard.insert(session_handle.as_str().to_string());
        }
        emit_screencast_state();

        let mut stream_props: HashMap<&str, Value<'_>> = HashMap::new();
        stream_props.insert("source_type", Value::from(SOURCE_MONITOR));
        stream_props.insert("id", Value::from("gamescope_0"));
        if let Some((w, h)) = node.size {
            stream_props.insert("size", Value::from((w, h)));
        }

        let streams = Value::from(vec![(node.id, stream_props)]);
        let streams_owned = OwnedValue::try_from(streams)
            .map_err(|e| fdo::Error::Failed(format!("streams value: {e}")))?;
        let mut results: HashMap<String, OwnedValue> = HashMap::new();
        results.insert("streams".into(), streams_owned);
        Ok((RESPONSE_SUCCESS, results))
    }
}

struct PortalRequest;

#[interface(name = "org.freedesktop.impl.portal.Request")]
impl PortalRequest {
    async fn close(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let path = emitter.path().to_owned();
        let _ = server.remove::<PortalRequest, _>(&path).await;
        Ok(())
    }
}

struct PortalSession;

#[interface(name = "org.freedesktop.impl.portal.Session")]
impl PortalSession {
    async fn close(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let path = emitter.path().to_owned();
        info!("[lotus-nest] screencast Session.Close {}", path.as_str());
        if let Ok(mut guard) = ACTIVE_SESSIONS.lock() {
            guard.remove(path.as_str());
        }
        emit_screencast_state();
        let _ = server.remove::<PortalSession, _>(&path).await;
        Ok(())
    }
}

async fn register_request(server: &ObjectServer, path: &OwnedObjectPath) -> zbus::Result<()> {
    let op = ObjectPath::try_from(path.as_str())?;
    let _ = server.at(op, PortalRequest).await?;
    Ok(())
}

async fn register_session(server: &ObjectServer, path: &OwnedObjectPath) -> zbus::Result<()> {
    let op = ObjectPath::try_from(path.as_str())?;
    let _ = server.at(op, PortalSession).await?;
    Ok(())
}

fn emit_picker_request(request_id: &str, app_id: &str) {
    let payload = serde_json::json!({
        "id": request_id,
        "appId": app_id,
        "sources": [{
            "id": "display",
            "kind": "monitor",
            "label": "Atrium display",
            "hint": "Game + overlays (Gamescope output)"
        }]
    });
    let ch = crate::nest_config::ipc_channel("screencast-pick");
    if !send_host_ipc(&ch, payload) {
        screencast_diag(&format!(
            "picker IPC delivery failed id={request_id} (host callback unavailable)"
        ));
        warn!(
            "[lotus-nest] screencast: failed to deliver picker id={request_id} to host ipcMain"
        );
    }
}

fn send_host_ipc(channel: &str, payload: serde_json::Value) -> bool {
    let Some(cb) = HOST_CALLBACK.get() else {
        return false;
    };
    let Ok(packed) = rmp_serde::encode::to_vec_named(&vec![(channel, payload)]) else {
        return false;
    };
    let mut wrapped = Vec::with_capacity(packed.len() + 1);
    wrapped.push(MSG_TYPE_DATA);
    wrapped.extend(packed);

    let wid = WINDOW_ID
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| "atrium-hud-window".to_string());
    cb.call((wid, vec![wrapped.into()]), ThreadsafeFunctionCallMode::NonBlocking)
        == napi::Status::Ok
}

#[derive(Debug, Clone)]
struct GamescopeNode {
    id: u32,
    name: Option<String>,
    size: Option<(i32, i32)>,
}

fn find_gamescope_node() -> Option<GamescopeNode> {
    let output = Command::new("pw-dump")
        .output()
        .map_err(|e| {
            warn!("[lotus-nest] screencast: pw-dump failed to spawn: {e}");
            e
        })
        .ok()?;
    if !output.status.success() {
        warn!(
            "[lotus-nest] screencast: pw-dump exited {:?}",
            output.status.code()
        );
        return None;
    }
    parse_gamescope_node_from_pw_dump(&output.stdout)
}

fn parse_gamescope_node_from_pw_dump(bytes: &[u8]) -> Option<GamescopeNode> {
    let root: JsonValue = serde_json::from_slice(bytes)
        .map_err(|e| {
            warn!("[lotus-nest] screencast: pw-dump JSON parse failed: {e}");
            e
        })
        .ok()?;
    let arr = root.as_array()?;
    let mut best: Option<GamescopeNode> = None;
    for entry in arr {
        let id = match entry.get("id").and_then(|v| v.as_u64()) {
            Some(id) if id > 0 && id <= u32::MAX as u64 => id as u32,
            _ => continue,
        };
        let props = entry
            .pointer("/info/props")
            .or_else(|| entry.get("props"))
            .cloned()
            .unwrap_or(JsonValue::Null);
        if !props.is_object() {
            continue;
        }
        let media_class = props_str(&props, "media.class").unwrap_or_default();
        if media_class != "Video/Source" {
            continue;
        }
        let node_name = props_str(&props, "node.name").unwrap_or_default();
        let media_name = props_str(&props, "media.name").unwrap_or_default();
        let app_name = props_str(&props, "application.name").unwrap_or_default();
        let blob = format!("{node_name} {media_name} {app_name}").to_ascii_lowercase();
        if !blob.contains("gamescope") {
            continue;
        }
        let size = parse_size(&props);
        let display_name = if !node_name.is_empty() {
            node_name.clone()
        } else {
            media_name.clone()
        };
        let candidate = GamescopeNode {
            id,
            name: Some(display_name),
            size,
        };
        if node_name.eq_ignore_ascii_case("gamescope") {
            return Some(candidate);
        }
        if best.is_none() {
            best = Some(candidate);
        }
    }
    best
}

fn props_str(props: &JsonValue, key: &str) -> Option<String> {
    props
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn parse_size(props: &JsonValue) -> Option<(i32, i32)> {
    if let Some(s) = props_str(props, "node.size") {
        let mut parts = s.split(['x', 'X', ',']);
        if let (Some(w_s), Some(h_s)) = (parts.next(), parts.next()) {
            if let (Ok(w), Ok(h)) = (w_s.trim().parse::<i32>(), h_s.trim().parse::<i32>()) {
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
        }
    }
    if let Some(arr) = props.get("node.size").and_then(|v| v.as_array()) {
        if arr.len() >= 2 {
            let w = arr[0]
                .as_i64()
                .or_else(|| arr[0].as_u64().map(|u| u as i64));
            let h = arr[1]
                .as_i64()
                .or_else(|| arr[1].as_u64().map(|u| u as i64));
            if let (Some(w), Some(h)) = (w, h) {
                if w > 0 && h > 0 && w <= i32::MAX as i64 && h <= i32::MAX as i64 {
                    return Some((w as i32, h as i32));
                }
            }
        }
    }
    let w = props
        .get("node.width")
        .and_then(|v| v.as_i64().or_else(|| v.as_u64().map(|u| u as i64)));
    let h = props
        .get("node.height")
        .and_then(|v| v.as_i64().or_else(|| v.as_u64().map(|u| u as i64)));
    match (w, h) {
        (Some(w), Some(h)) if w > 0 && h > 0 && w <= i32::MAX as i64 && h <= i32::MAX as i64 => {
            Some((w as i32, h as i32))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pw_dump_picks_exact_gamescope_name() {
        let sample = br#"[
          {
            "id": 40,
            "info": {
              "props": {
                "media.class": "Video/Source",
                "node.name": "xdg-desktop-portal-gamescope",
                "node.size": "800x600"
              }
            }
          },
          {
            "id": 77,
            "info": {
              "props": {
                "media.class": "Video/Source",
                "node.name": "gamescope",
                "node.size": "1280x800"
              }
            }
          }
        ]"#;
        let node = parse_gamescope_node_from_pw_dump(sample).expect("node");
        assert_eq!(node.id, 77);
        assert_eq!(node.name.as_deref(), Some("gamescope"));
        assert_eq!(node.size, Some((1280, 800)));
    }

    #[test]
    fn parse_pw_dump_skips_non_video_and_zero_id() {
        let sample = br#"[
          { "id": 0, "info": { "props": { "media.class": "Video/Source", "node.name": "gamescope" } } },
          { "id": 9, "info": { "props": { "media.class": "Audio/Source", "node.name": "gamescope" } } }
        ]"#;
        assert!(parse_gamescope_node_from_pw_dump(sample).is_none());
    }
}
