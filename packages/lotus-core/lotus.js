const { spawn } = require('child_process');
const path = require('path');
const fs = require('fs');

// Ensure LOTUS_RESOURCES_PATH points to the packaged resources directory
if (!process.env.LOTUS_RESOURCES_PATH) {
    const resourcesPath = path.join(__dirname, 'resources');
    if (fs.existsSync(resourcesPath)) {
        process.env.LOTUS_RESOURCES_PATH = resourcesPath;
    }
}

// Auto-fix for Linux TLS allocation issue (ERR_DLOPEN_FAILED)
// This must run BEFORE loading the native module in index.js
if (process.platform === 'linux') {
    const requiredTunable = 'glibc.rtld.optional_static_tls=16384';
    const currentTunables = process.env.GLIBC_TUNABLES || '';
    const alreadyFixed = process.env.LOTUS_TLS_FIXED === '1';

    if (!alreadyFixed && !currentTunables.includes('optional_static_tls=')) {
        console.log(`[LOTUS] Detected Linux. Respawning with ${requiredTunable} to prevent TLS allocation issues...`);
        const { spawnSync } = require('child_process');
        // Node: [node, main.js, ...user]. SEA: [host, host, ...user].
        // SEA spawns the host binary directly (no script arg needed);
        // Node requires the entry script (process.argv[1]) to know what to run.
        const isNode = path.basename(process.execPath).toLowerCase().startsWith('node');
        let childArgs;
        if (isNode) {
            childArgs = process.execArgv.concat(process.argv.slice(1));
        } else {
            let userArgs = process.argv.slice(1);
            while (userArgs.length && (userArgs[0] === process.execPath || userArgs[0] === process.argv[0] || path.basename(String(userArgs[0])) === path.basename(process.execPath) || String(userArgs[0]).endsWith('/main.js'))) {
                userArgs = userArgs.slice(1);
            }
            childArgs = process.execArgv.concat(userArgs);
        }
        const result = spawnSync(process.execPath, childArgs, {
            stdio: 'inherit',
            env: {
                ...process.env,
                GLIBC_TUNABLES: currentTunables ? `${currentTunables}:${requiredTunable}` : requiredTunable,
                LOTUS_TLS_FIXED: '1',
            }
        });

        process.exit(result.status ?? 0);
        return;
    }
}

// Windows ANGLE DLL discovery
// This MUST run BEFORE loading the native module (index.js).
// Native modules with hardware acceleration on Windows need ANGLE Dlls (libEGL.dll, libGLESv2.dll).
// By appending our packaged windows/ directory to PATH, the OS loader can find them.
if (process.platform === 'win32') {
    const path = require('path');
    const fs = require('fs');
    const angleDllDir = path.join(__dirname, 'windows');
    if (fs.existsSync(angleDllDir)) {
        // Find the correct casing for the PATH env var
        const pathKey = Object.keys(process.env).find(k => k.toLowerCase() === 'path') || 'PATH';
        // Prepend our directory so it takes precedence over system DLLs if any
        process.env[pathKey] = `${angleDllDir}${path.delimiter}${process.env[pathKey] || ''}`;
    }
}


const {
    App,
    createWindow,
    resolveScreenCastPick,
    setNestConfig: nativeSetNestConfig,
    registerSurfacePolicy,
    dispatchToSurface
} = require('./index.js');
const EventEmitter = require('events');
const crypto = require('node:crypto');

let msgpackr;
try {
    msgpackr = require('msgpackr');
} catch (e) {
    console.warn('msgpackr not found, IPC will fail if binary');
}

const hostIpcPolicy = require('./host_ipc_policy.js');
const hostIpcRouter = new hostIpcPolicy.HostIpcPolicyRouter();
const { normalizeOriginIpc: normalizeOrigin } = require('./origin_normalize.js');
const { registerHostRegistry, resetHostRegistry } = require('./lotus-host-registry.js');

// Publish host IPC handles for sandbox/policy modules (avoids require cycles).
registerHostRegistry({
    hostIpcRouter,
    hostIpcPolicy,
    getIpcPort: () => ipcServerPort,
});

const windows = new Map();
const { IpcMain, MessageAssembler, MSG_TYPE_CONTROL, MSG_TYPE_DATA, MSG_TYPE_CHUNK } = require('./lib/ipc.js')({
    windows,
    hostIpcRouter,
    hostIpcPolicy,
    msgpackr,
    dispatchToSurface,
    normalizeOrigin,
});

const isProfiling = process.argv.includes('--profile');
const startTime = Date.now();
if (isProfiling) {
    console.log(`[PROFILE] Node.js process started at ${new Date(startTime).toISOString()}`);
}

const ipcMain = new IpcMain();
let globalApp = null;
let ipcServerPort = 0;
registerHostRegistry({
    getIpcPort: () => ipcServerPort,
});
let systemTheme = 'light';
let vfsInitialized = false;
const eventQueue = new Map();
const globalPackers = new Map();
const globalUnpackers = new Map();

function detectLinuxThemeNode() {
    if (process.platform !== 'linux') return null;
    try {
        const { execFileSync } = require('node:child_process');
        try {
            const out = execFileSync('gsettings', ['get', 'org.gnome.desktop.interface', 'color-scheme'], {
                encoding: 'utf8',
                stdio: ['ignore', 'pipe', 'ignore'],
                timeout: 500
            }).toLowerCase();
            if (out.includes('prefer-dark')) return 'dark';
            if (out.includes('prefer-light') || out.includes('default')) return 'light';
        } catch {}
        try {
            const out = execFileSync('gsettings', ['get', 'org.gnome.desktop.interface', 'gtk-theme'], {
                encoding: 'utf8',
                stdio: ['ignore', 'pipe', 'ignore'],
                timeout: 500
            }).toLowerCase();
            if (out.includes('-dark') || out.includes(':dark')) return 'dark';
        } catch {}
    } catch {}
    return null;
}

/**
 * Validates platform security gating for requested isolation parameters.
 * Fails closed with E_SECURITY_ISOLATION_UNSUPPORTED_PLATFORM when secure: true
 * (separateProcess: true) is requested without verified OS sandbox support.
 */
function validatePlatformSecurityIsolation(options = {}) {
    if (!options || typeof options !== 'object') return;
    const isSecure = options.secure === true || options.sandbox === true;
    const separateProcess = options.separateProcess !== false; // defaults to true when sandbox/secure: true
    if (!isSecure || !separateProcess) {
        return;
    }

    if (process.platform !== 'linux') {
        const err = new Error(
            `Process-isolated secure engine is not supported on platform "${process.platform}". ` +
            `Opt into in-process hosting via { separateProcess: false } or run on a supported platform.`
        );
        err.code = 'E_SECURITY_ISOLATION_UNSUPPORTED_PLATFORM';
        throw err;
    }

    // Flatpak sandboxes block nested CLONE_NEWUSER / CLONE_NEWNET creation
    try {
        const fs = require('node:fs');
        if (process.env.FLATPAK_ID || fs.existsSync('/.flatpak-info')) {
            const err = new Error(
                'Process-isolated secure engine cannot spawn nested user/network namespaces inside a Flatpak sandbox.'
            );
            err.code = 'E_SECURITY_ISOLATION_UNSUPPORTED_PLATFORM';
            throw err;
        }
        if (fs.existsSync('/proc/sys/kernel/unprivileged_userns_clone')) {
            const val = fs.readFileSync('/proc/sys/kernel/unprivileged_userns_clone', 'utf8').trim();
            if (val === '0') {
                const err = new Error(
                    'Process-isolated secure engine requires unprivileged user namespaces, ' +
                    'but /proc/sys/kernel/unprivileged_userns_clone is 0.'
                );
                err.code = 'E_SECURITY_ISOLATION_UNSUPPORTED_PLATFORM';
                throw err;
            }
        }
        if (fs.existsSync('/proc/sys/kernel/apparmor_restrict_unprivileged_userns')) {
            const val = fs.readFileSync('/proc/sys/kernel/apparmor_restrict_unprivileged_userns', 'utf8').trim();
            if (val === '1') {
                const err = new Error(
                    'Process-isolated secure engine requires unprivileged user namespaces, ' +
                    'but kernel.apparmor_restrict_unprivileged_userns is active.'
                );
                err.code = 'E_SECURITY_ISOLATION_UNSUPPORTED_PLATFORM';
                throw err;
            }
        }
    } catch (e) {
        if (e.code === 'E_SECURITY_ISOLATION_UNSUPPORTED_PLATFORM') throw e;
    }
}

ipcMain.on('__lotus_select_toggle', (payload, clientId) => {
    if (!clientId) return;
    const windowId = clientId.split(':')[0];
    const win = windows.get(windowId);
    if (win && win.handle && payload) {
        win.handle.updateSelectControl(payload.id || '', payload.selectedIndices || []);
    }
});

ipcMain.on('__lotus_select_choice', (payload, clientId) => {
    if (!clientId) return;
    const windowId = clientId.split(':')[0];
    const win = windows.get(windowId);
    if (win && win.handle && payload) {
        win.handle.submitSelectControl(payload.id || '', payload.selectedIndices || []);
        win._hideSelectOverlay();
    }
});

ipcMain.on('__lotus_select_dismiss', (payload, clientId) => {
    if (!clientId) return;
    const windowId = clientId.split(':')[0];
    const win = windows.get(windowId);
    if (win && win.handle && payload) {
        win.handle.dismissSelectControl(payload.id || '');
        win._hideSelectOverlay();
    }
});

ipcMain.on('__lotus_select_resize', (payload, clientId) => {
    if (!clientId) return;
    const windowId = clientId.split(':')[0];
    const win = windows.get(windowId);
    if (win && payload && payload.height) {
        win._resizeSelectOverlay(payload.height, payload.id);
    }
});

ipcMain.on('__lotus_select_ready', (_payload, clientId) => {
    if (!clientId) return;
    const windowId = clientId.split(':')[0];
    const win = windows.get(windowId);
    if (win) {
        win._selectOverlayReady = true;
        if (win._pendingSelectPayload) {
            win.sendToPaneRenderer('__lotus_select_overlay', 'populate-select', win._pendingSelectPayload, true);
            win._pendingSelectPayload = null;
        }
    }
});

function crashChromePaneId(paneId) {
    return `__lotus_crash_${paneId}`;
}

function parseSurfaceId(surfaceId) {
    if (!surfaceId || typeof surfaceId !== 'string') return null;
    const idx = surfaceId.indexOf(':');
    if (idx <= 0 || idx >= surfaceId.length - 1) return null;
    return {
        windowId: surfaceId.slice(0, idx),
        paneId: surfaceId.slice(idx + 1),
    };
}

const CRASH_CHROME_Z_INDEX = 2_000_000;

function ensureCrashChromePane(win, pane) {
    const crashId = crashChromePaneId(pane.id);
    let crash = win.panes.get(crashId);
    if (crash) return crash;

    const layout = pane._layout || {};
    // Absolute high-z overlay — never participates in dock layout. The remote keeps its
    // dock slot (and vsync) underneath while chrome covers the slot visually.
    // paneId in the query lets Respawn arm even if the first crash-info push races load.
    crash = win.createPane(crashId, {
        url: `lotus-resource://localhost/surface-crash.html?paneId=${encodeURIComponent(pane.id)}`,
        x: layout.x || 0,
        y: layout.y || 0,
        width: layout.width || 0,
        height: layout.height || 0,
        zIndex: CRASH_CHROME_Z_INDEX,
        anchor: Anchor.None,
        dockOrder: 0,
        visible: false,
        sandbox: false,
        secure: false,
    });
    return crash;
}

function buildCrashInfoPayload(pane, surfaceId) {
    const crashed = pane?._crashed || {};
    return {
        paneId: pane.id,
        surfaceId: surfaceId || pane.surfaceId || null,
        code: crashed.code ?? null,
        sig: crashed.sig || null,
        reason: crashed.reason || null,
        isolated: crashed.isolated === true,
        autoRespawnFailures: crashed.autoRespawnFailures || 0,
    };
}

function pushCrashInfoToChrome(win, crash, pane, surfaceId) {
    if (!win || !crash || !pane?._crashed) return;
    const info = buildCrashInfoPayload(pane, surfaceId);
    // Latch like select-overlay `_pendingSelectPayload`: crash-info sent before the
    // chrome page's WS is up is recovered on `__lotus_crash_ready`.
    crash._pendingCrashInfo = info;
    win.sendToPaneRenderer(crash.id, 'crash-info', info, true);
}

function coverRemoteWithCrashChrome(win, pane, crash) {
    if (!win?.handle || !pane || !crash) return;
    if (typeof win.handle.coverRemoteWithCrashChrome === 'function') {
        win.handle.coverRemoteWithCrashChrome(pane.id, crash.id);
        crash.visible = true;
        pane.visible = true;
        return;
    }
    // Fallback without native cover helper: keep remote in the compositor and stack chrome.
    win.handle.setPaneVisible(pane.id, true);
    crash.visible = true;
    win.handle.setPaneVisible(crash.id, true);
}

const AUTO_RESPAWN_HEALTHY_MS = 5000;
const AUTO_RESPAWN_BACKOFF_MS = 250;

function clearAutoRespawnHealthyTimer(pane) {
    if (pane?._autoRespawnHealthyTimer) {
        clearTimeout(pane._autoRespawnHealthyTimer);
        pane._autoRespawnHealthyTimer = null;
    }
}

function resetAutoRespawnStreak(pane) {
    if (!pane) return;
    clearAutoRespawnHealthyTimer(pane);
    pane._autoRespawnFailures = 0;
}

function armAutoRespawnHealthyReset(pane) {
    if (!pane) return;
    clearAutoRespawnHealthyTimer(pane);
    pane._autoRespawnHealthyTimer = setTimeout(() => {
        pane._autoRespawnHealthyTimer = null;
        pane._autoRespawnFailures = 0;
    }, AUTO_RESPAWN_HEALTHY_MS);
    if (typeof pane._autoRespawnHealthyTimer.unref === 'function') {
        pane._autoRespawnHealthyTimer.unref();
    }
}

function stepPlaneDim(physPx) {
    const STEP = 512;
    const MAX = 4096;
    const grown = Math.ceil(physPx * 1.5);
    return Math.min(MAX, Math.max(STEP, Math.ceil(grown / STEP) * STEP));
}

function sanitizePaneShm(pane) {
    if (!pane?._shm || typeof resetRemotePaneShm !== 'function') return;
    // If layout grew past the sealed plane (e.g. after native realloc or HiDPI
    // maximize), mint a fresh stepped plane so CreateSurface on respawn fits.
    try {
        const layoutW = Math.max(1, Math.round(pane._layout?.width || pane._shm.width || 800));
        const layoutH = Math.max(1, Math.round(pane._layout?.height || pane._shm.height || 600));
        // Prefer physical ceiling already stored on the plane; else step from CSS layout.
        const needW = stepPlaneDim(layoutW);
        const needH = stepPlaneDim(layoutH);
        const curW = pane._shm.maxWidth || pane._shm.width || 0;
        const curH = pane._shm.maxHeight || pane._shm.height || 0;
        if (
            (needW > curW || needH > curH) &&
            typeof allocateRemotePaneShm === 'function'
        ) {
            const fresh = allocateRemotePaneShm(
                `respawn_${pane.id}_${Date.now()}`,
                Math.max(needW, curW),
                Math.max(needH, curH)
            );
            fresh.width = layoutW;
            fresh.height = layoutH;
            fresh.maxWidth = Math.max(needW, curW);
            fresh.maxHeight = Math.max(needH, curH);
            pane._shm = fresh;
            return;
        }
    } catch (_) {}
    const pixelRwFd = pane._shm.pixelRwFd ?? pane._shm.rwFd ?? -1;
    const ackRwFd = pane._shm.ackRwFd ?? -1;
    try {
        resetRemotePaneShm(pixelRwFd, ackRwFd);
    } catch (_) {}
}

function showHostCrashChrome(surfaceId, crashInfo = {}) {
    const parsed = parseSurfaceId(surfaceId);
    if (!parsed) return;
    const win = windows.get(parsed.windowId);
    if (!win) return;
    const pane = win.panes.get(parsed.paneId);
    if (!pane || !pane.isRemote) return;

    // Fault-injection demos stash a human label (SIGSYS/SIGABRT/watchdog) because the
    // process is always terminated with SIGKILL (blockable signals are unreliable).
    const fault = pane._faultInjection || null;
    pane._faultInjection = null;
    if (fault?.sig && (!crashInfo.sig || crashInfo.sig === 'SIGKILL')) {
        crashInfo.sig = fault.sig;
    }
    if (fault?.reason && !crashInfo.reason) {
        crashInfo.reason = fault.reason;
    }

    pane._crashed = {
        code: crashInfo.code ?? null,
        sig: fault?.sig || crashInfo.sig || null,
        reason: fault?.reason || crashInfo.reason || null,
        isolated: crashInfo.isolated === true,
        instanceId: crashInfo.instanceId,
        autoRespawnFailures: pane._autoRespawnFailures || 0,
    };
    pane._engineInstance = null;
    pane._respawning = false;

    // Sanitize SHM ring buffer immediately so dead-engine frames cannot be consumed.
    sanitizePaneShm(pane);

    const crash = ensureCrashChromePane(win, pane);
    // Keep the remote docked+visible under opaque host chrome so a later respawn already
    // has a compositor slot / vsync path — never swap to a frozen SHM flash.
    coverRemoteWithCrashChrome(win, pane, crash);
    pushCrashInfoToChrome(win, crash, pane, surfaceId);
    // Retry while the chrome page brings up its WS — first paint often races this push.
    if (crash._crashInfoRetryTimer) {
        clearInterval(crash._crashInfoRetryTimer);
    }
    let tries = 0;
    crash._crashInfoRetryTimer = setInterval(() => {
        if (!pane._crashed || !crash._pendingCrashInfo) {
            clearInterval(crash._crashInfoRetryTimer);
            crash._crashInfoRetryTimer = null;
            return;
        }
        win.sendToPaneRenderer(crash.id, 'crash-info', crash._pendingCrashInfo, true);
        if (++tries >= 15) {
            clearInterval(crash._crashInfoRetryTimer);
            crash._crashInfoRetryTimer = null;
        }
    }, 100);
}

const _respawnInFlight = new Map();
const RESPAWN_FIRST_FRAME_MS = 20000;

/**
 * Arm before acquireSecureEngine. Ready requires BOTH:
 * 1. Verified navigation commit (`load-status === 'complete'`), AND
 * 2. Verified post-load host GL texture upload (`remote-frame-composited`).
 */
function waitForRespawnReady(pane, win, timeoutMs) {
    return new Promise((resolve) => {
        let settled = false;
        let loadComplete = false;
        let compositedAfterLoad = false;
        let latestCompositedSeq = 0;
        let postLoadFallbackTimer = null;

        const finish = (ok, reason) => {
            if (settled) return;
            settled = true;
            clearTimeout(timer);
            if (postLoadFallbackTimer) clearTimeout(postLoadFallbackTimer);
            pane.removeListener('remote-frame-composited', onComposited);
            pane.removeListener('load-status', onLoad);
            resolve({ ok, reason, pubSeq: latestCompositedSeq });
        };

        const onComposited = (pubSeq) => {
            const seq = Number(pubSeq) || 0;
            if (seq > latestCompositedSeq) {
                latestCompositedSeq = seq;
            } else if (latestCompositedSeq === 0) {
                latestCompositedSeq = 1;
            }
            if (loadComplete) {
                compositedAfterLoad = true;
                finish(true, 'verified-load-and-composited');
            }
        };

        const onLoad = (status) => {
            if (status === 'failed') {
                finish(false, 'load-failed');
                return;
            }
            if (status === 'complete') {
                loadComplete = true;
                if (win?.handle && typeof win.handle.requestRedraw === 'function') {
                    win.handle.requestRedraw();
                }
                if (compositedAfterLoad || latestCompositedSeq >= 2) {
                    finish(true, 'verified-load-and-composited');
                } else if (!postLoadFallbackTimer) {
                    postLoadFallbackTimer = setTimeout(() => {
                        postLoadFallbackTimer = null;
                        if (win?.handle && typeof win.handle.requestRedraw === 'function') {
                            win.handle.requestRedraw();
                        }
                        if (latestCompositedSeq >= 1) {
                            finish(true, 'verified-load-and-initial-composited');
                        }
                    }, 120);
                }
            }
        };

        const timer = setTimeout(() => finish(false, 'timeout'), timeoutMs);
        pane.on('remote-frame-composited', onComposited);
        pane.on('load-status', onLoad);
    });
}

function restoreSurfaceGrants(pane) {
    if (!pane?.surfaceId || !hostIpcRouter?.surfaceTracker) return;
    const surface = hostIpcRouter.surfaceTracker.getSurface(pane.surfaceId);
    if (!surface) return;
    const channels = Array.isArray(pane._allowedChannels) ? pane._allowedChannels : [];
    const origins = Array.isArray(pane._trustedOrigins) ? pane._trustedOrigins : [];
    surface.allowedChannels = new Set(channels);
    surface.trustedOrigins = new Set(origins.map((o) => {
        try {
            return normalizeOrigin(o);
        } catch (_) {
            return o;
        }
    }).filter((o) => o && o !== 'null')); // opaque "null" never grants trust
    // Dying-generation failNavigation leaves navigationState=failed and empty grants.
    // Re-arm so CreateSurface can bake a coherent bridge for the successor.
    if (surface.navigationState === 'failed') {
        surface.navigationState = 'provisional';
        surface.ipcEligible = false;
    }
    if (typeof hostIpcPolicy.syncSurfacePolicyToNative === 'function') {
        hostIpcPolicy.syncSurfacePolicyToNative(surface);
    }
}

function revealRemoteAfterRespawn(win, pane, crash) {
    pane._crashed = null;
    pane._respawning = false;
    // Remote was already visible under chrome (vsync path). Only lift the cover.
    if (crash) {
        if (crash._crashInfoRetryTimer) {
            clearInterval(crash._crashInfoRetryTimer);
            crash._crashInfoRetryTimer = null;
        }
        crash._pendingCrashInfo = null;
        crash.visible = false;
        win.handle.setPaneVisible(crash.id, false);
    }
    pane.visible = true;
    win.handle.setPaneVisible(pane.id, true);
    if (typeof win.handle.clearRemoteCrashCover === 'function') {
        win.handle.clearRemoteCrashCover(pane.id);
    }
}

async function respawnCrashedSurface(surfaceId) {
    const parsed = parseSurfaceId(surfaceId);
    if (!parsed) {
        return { respawned: false, error: 'Invalid surfaceId' };
    }
    if (_respawnInFlight.has(surfaceId)) {
        return _respawnInFlight.get(surfaceId);
    }

    const run = (async () => {
        return { respawned: false, error: 'Multi-process sandboxed panes are disabled in this build' };
    })();

    _respawnInFlight.set(surfaceId, run);
    try {
        return await run;
    } finally {
        _respawnInFlight.delete(surfaceId);
    }
}

ipcMain.on('__lotus_crash_respawn', async (payload, clientId) => {
    const paneId = payload?.paneId;
    if (!paneId || !clientId) return;
    const windowId = clientId.split(':')[0];
    const win = windows.get(windowId);
    const pane = win?.panes.get(paneId);
    const surfaceId = pane?.surfaceId || `${windowId}:${paneId}`;
    const result = await respawnCrashedSurface(surfaceId);
    if (win) {
        const crashId = crashChromePaneId(paneId);
        // Only ack the crash chrome while it is still the visible slot. After a
        // successful reveal the chrome pane is hidden; a late result is harmless.
        win.sendToPaneRenderer(crashId, 'crash-respawn-result', result, true);
    }
});

ipcMain.on('__lotus_crash_ready', (_payload, clientId) => {
    if (!clientId) return;
    const [windowId, crashPaneId] = clientId.split(':');
    if (!windowId || !crashPaneId || !crashPaneId.startsWith('__lotus_crash_')) return;
    const paneId = crashPaneId.slice('__lotus_crash_'.length);
    const win = windows.get(windowId);
    const pane = win?.panes.get(paneId);
    const crash = win?.panes.get(crashPaneId);
    if (!win || !pane?._crashed || !crash) return;
    // Prefer the latched payload (mirrors `__lotus_select_ready` + `_pendingSelectPayload`).
    const info = crash._pendingCrashInfo || buildCrashInfoPayload(pane, pane.surfaceId);
    crash._pendingCrashInfo = info;
    win.sendToPaneRenderer(crashPaneId, 'crash-info', info, true);
});

function ensureApp() {
    if (!globalApp) {
        if (isProfiling) console.log("[PROFILE] Initializing Lotus App...");
        
        // Read package.json to get app identifier
        let appIdentifier = 'lotus'; // default fallback
        try {
            const fs = require('fs');
            const path = require('path');
            const pkgPath = path.join(process.cwd(), 'package.json');
            if (fs.existsSync(pkgPath)) {
                const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
                // Use 'name' field from package.json (e.g., "servo-node" -> "servo-node")
                // Or use a custom 'appId' field if provided
                appIdentifier = pkg.appId || pkg.name || 'lotus';
            }
        } catch (e) {
            console.warn('[Lotus] Could not read package.json, using default app identifier');
        }

        // Browser bundle injected into Servo panes. The page IPC bootstrap
        // reads window.msgpackr. The UMD build attaches to `exports` when a
        // CommonJS `module` is in scope, which leaves window.msgpackr unset.
        let msgpackrSource = '// msgpackr not found';
        try {
            const path = require('path');
            const fs = require('fs');
            const candidates = [
                path.join(path.dirname(process.execPath), 'msgpackr-renderer.js'),
                path.join('/usr/lib', path.basename(process.execPath), 'msgpackr-renderer.js'),
                path.join('/app/lib', path.basename(process.execPath), 'msgpackr-renderer.js'),
            ];
            let dir = __dirname;
            for (let i = 0; i < 6; i++) {
                candidates.push(path.join(dir, 'node_modules', 'msgpackr', 'dist', 'index.min.js'));
                const parent = path.dirname(dir);
                if (parent === dir) break;
                dir = parent;
            }
            const found = candidates.find((p) => {
                try { return fs.existsSync(p); } catch (_) { return false; }
            });
            if (!found) {
                console.warn('[Lotus] msgpackr browser bundle not found');
            } else {
                const raw = fs.readFileSync(found, 'utf8');
                msgpackrSource =
                    '(function(window){\n' +
                    raw +
                    '\nif (typeof window.msgpackr === "undefined" && typeof globalThis !== "undefined" && globalThis.msgpackr) window.msgpackr = globalThis.msgpackr;\n' +
                    '}).call(typeof window !== "undefined" ? window : this, typeof window !== "undefined" ? window : this);\n';
                console.log('[Lotus] msgpackr renderer', found, 'bytes', raw.length);
            }
        } catch (e) {
            console.warn('[Lotus] Could not load msgpackr source for renderer:', e.message);
        }

        const getUnpacker = (clientId) => {
            if (!globalUnpackers.has(clientId)) {
                globalUnpackers.set(clientId, new msgpackr.Unpackr({ useRecords: false }));
            }
            return globalUnpackers.get(clientId);
        };

        const resetClientDictionaries = (clientId) => {
            const [windowId] = clientId.split(':');
            if (isProfiling) console.log(`[PROFILE] Resetting msgpackr dictionaries for window ${windowId} and its panes`);
            
            // Purge ALL dictionaries associated with this window (main and panes)
            for (const key of globalPackers.keys()) {
                if (key === windowId || key.startsWith(`${windowId}:`)) {
                    globalPackers.delete(key);
                }
            }
            for (const key of globalUnpackers.keys()) {
                if (key === windowId || key.startsWith(`${windowId}:`)) {
                    globalUnpackers.delete(key);
                }
            }
        };

        const assembler = new MessageAssembler((clientId, fullBuffer, unpacker) => {
            try {
                const msg = unpacker.unpack(fullBuffer);
                const [windowId, rawPaneId] = clientId.split(':');
                const targetPaneId = rawPaneId || (msg && msg.pane_id) || 'main';
                handleProcessedMsg(windowId, targetPaneId, msg);
            } catch (e) {
                console.error(`[lotus] Failed to unpack reassembled message for ${clientId}:`, e);
            }
        });

        const handleProcessedMsg = (windowId, paneId, msg) => {
            const actualPaneId = (msg && msg.pane_id) || paneId || 'main';
            const clientId = `${windowId}:${actualPaneId}`;

            // Re-attach window_id and pane_id for compatibility with existing emitters/handlers
            if (msg && typeof msg === 'object') {
                msg.window_id = windowId;
                msg.pane_id = actualPaneId;
            }

            // Handle app-ready event
            if (msg.event === 'app-ready') {
                if (isProfiling) console.log(`[PROFILE] App/IPC Ready event received.`);
                ipcServerPort = msg.ipc_port || ipcServerPort;
                ipcMain.emit('ready', msg);
                return;
            }

            // All other events should have a window_id
            const win = windows.get(windowId);
            
            // If the window isn't in our map yet, or if there's already a queue being drained,
            // we MUST queue the event to ensure it's not processed before the application 
            // has a chance to attach its listeners (e.g. win.on('ready')).
            if (windowId && (!win || eventQueue.has(windowId))) {
                if (!eventQueue.has(windowId)) eventQueue.set(windowId, []);
                eventQueue.get(windowId).push(msg);
                return;
            }

            // Intercept Renderer-initiated 'ready' events sent via batched array.
            // These signal DOM readiness and require a msgpackr dictionary reset.
            if (Array.isArray(msg) && msg.length > 0) {
                msg.forEach(m => {
                    if (Array.isArray(m) && m[0] === 'ready') {
                        resetClientDictionaries(clientId);
                        if (win) {
                            win.emit('ready', m[1]);
                            win.emit('dom-ready', m[1]);
                        }
                    }
                });
            }

            processEvent(win, msg);
        };

        if (process.platform === 'linux' && !process.env.LOTUS_SYSTEM_THEME) {
            const detected = detectLinuxThemeNode();
            if (detected) {
                process.env.LOTUS_SYSTEM_THEME = detected;
                systemTheme = detected;
                if (detected === 'dark' && !process.env.GTK_THEME) {
                    process.env.GTK_THEME = 'Adwaita:dark';
                }
            }
        }

        function handleInboundInvoke(clientId, json) {
            if (!json || json.type !== 'invoke') return;
            const targetClientId = clientId || 'main-window:main';
            let surface = hostIpcRouter.surfaceTracker.getSurface(targetClientId);
            if (!surface && !targetClientId.includes(':')) {
                surface = hostIpcRouter.surfaceTracker.getSurface(`${targetClientId}:main`);
            }

            if (surface && surface.secure) {
                if (!hostIpcRouter.track2Methods.has(json.method)) {
                    const errMessage = `E_METHOD_NOT_FOUND: Method "${json.method}" is not authorized for sandboxed surface`;
                    const replyEnvelope = {
                        type: 'reply',
                        id: json.id,
                        error: errMessage
                    };
                    const jsonBuf = Buffer.from(JSON.stringify(replyEnvelope));
                    if (typeof dispatchToSurface === 'function') {
                        try { dispatchToSurface(surface.surfaceId, jsonBuf); } catch (_) {}
                    }
                    ipcMain.emit('security-violation', {
                        surfaceId: targetClientId,
                        method: json.method,
                        error: errMessage,
                        payload: json.payload
                    });
                    return;
                }
            }

            const payload = Object.assign({}, json.payload || {});
            payload._replyId = json.id;
            payload._documentId = json.documentId;
            ipcMain.emit(json.method, payload, clientId);
        }

        globalApp = new App((clientId, messages) => {
            if (!msgpackr) return;
            const unpacker = getUnpacker(clientId);
            const [windowId, rawPaneId] = clientId.split(':');
            
            for (const data of messages) {
                try {
                    const type = data[0];
                    if (type === MSG_TYPE_DATA) {
                        try {
                            const msg = unpacker.unpack(data.subarray(1));
                            const targetPaneId = rawPaneId || (msg && msg.pane_id) || 'main';
                            handleProcessedMsg(windowId, targetPaneId, msg);
                        } catch (unpackErr) {
                            if (data[1] === 0x7B) {
                                const json = JSON.parse(data.subarray(1).toString('utf8'));
                                handleInboundInvoke(clientId, json);
                            } else {
                                throw unpackErr;
                            }
                        }
                    } else if (type === MSG_TYPE_CHUNK) {
                        assembler.handleChunk(clientId, data, unpacker);
                    } else if (type === 0x7B) { // '{' character - Track 2 JSON frame
                        try {
                            const json = JSON.parse(data.toString('utf8'));
                            handleInboundInvoke(clientId, json);
                        } catch (e) {
                            console.error(`[lotus] Failed to process Track 2 JSON frame for ${clientId}:`, e);
                        }
                    }
                } catch (e) {
                    console.error(`[lotus] Failed to process event for ${clientId}:`, e);
                }
            }
        }, isProfiling, appIdentifier, msgpackrSource);
    }
    return globalApp;
}

function processEvent(win, msg) {
    const windowId = msg.window_id;
    const paneId = msg.pane_id;

    if (msg.event === 'app-ready') {
        if (msg.system_theme) {
            systemTheme = msg.system_theme;
        }
        return;
    }

    if (msg.event === 'theme-changed') {
        if (msg.theme) {
            systemTheme = msg.theme;
            for (const w of windows.values()) {
                if (w.selectMenuOptions && (w.selectMenuOptions.theme === 'auto' || !w.selectMenuOptions.theme)) {
                    w.setSelectMenuTheme('auto');
                }
            }
        }
        return;
    }

    if (msg.event === '_internal-created') {
        if (isProfiling) {
            const time = Date.now() - startTime;
            console.log(`[PROFILE] Window ${windowId} NATIVE CREATED event received by JS after ${time}ms`);
        }
        if (win) {
            if (typeof msg.maximized === 'boolean') {
                win.maximized = msg.maximized;
            }
            // Emit a synthetic resize with the ACTUAL window dimensions immediately after
            // the window handle is created. This corrects stale pane rects when restoreState
            // restores the window to a different size than the hardcoded initial values.
            if (msg.logicalWidth && msg.logicalHeight) {
                win._logicalWidth = msg.logicalWidth;
                win._logicalHeight = msg.logicalHeight;
                if (msg.width && msg.logicalWidth > 0) {
                    win._scaleFactor = msg.width / msg.logicalWidth;
                }
                const resizePayload = {
                    width: msg.width,
                    height: msg.height,
                    logicalWidth: msg.logicalWidth,
                    logicalHeight: msg.logicalHeight,
                    maximized: win.maximized
                };
                win.emit('resize', resizePayload);
                win.emit('resized', resizePayload);
            }
        }
        return;
    }

    if (msg.event === 'select-element-open') {
        if (win) {
            win._handleSelectOpen(msg);
        }
        return;
    }

    if (msg.event === 'select-element-close') {
        if (win) {
            win._handleSelectClose(msg);
        }
        return;
    }

    if (msg.event === 'load-status') {
        const pane = win ? win.panes.get(paneId) : null;
        const surfaceId = `${msg.window_id}:${paneId}`;

        if (win && pane) {
            if (msg.status === 'started') {
                const targetUrl = msg.url || pane._pendingUrl || 'about:blank';
                // Q3: Page-initiated navigation carries target URL from engine.
                // If no navigation was pending or a new target URL arrived, start new provisional navigation.
                if (!pane._pendingNavId || (msg.url && msg.url !== pane._pendingUrl)) {
                    const navId = `nav-${crypto.randomBytes(8).toString('hex')}`;
                    pane._pendingNavId = navId;
                    pane._pendingUrl = targetUrl;
                    hostIpcRouter.surfaceTracker.startNavigation(surfaceId, navId, targetUrl);
                }
            } else if (msg.status === 'complete') {
                const finalUrl = msg.url;
                const navId = pane._pendingNavId;
                pane._pendingNavId = null;
                pane._pendingUrl = null;

                try {
                    // Q1: Commit only from the engine's reported finalUrl; fail closed if missing.
                    if (!finalUrl) {
                        const err = new Error('E_NAVIGATION_NO_URL: Engine reported no committed URL on complete');
                        err.code = 'E_NAVIGATION_NO_URL';
                        throw err;
                    }
                    hostIpcRouter.surfaceTracker.commitNavigation(surfaceId, navId, finalUrl);
                } catch (e) {
                    // Q2 (Attack 2): On any commit failure, fail closed!
                    // Revoke channels, revoke trusted origins, drop eligibility, rotate documentId
                    const surface = hostIpcRouter.surfaceTracker.getSurface(surfaceId);
                    if (surface) {
                        surface.navigationState = 'failed';
                        surface.ipcEligible = false;
                        surface.allowedChannels = new Set();
                        surface.trustedOrigins = new Set();
                        surface.activeDocumentId = `doc-failed-${crypto.randomBytes(8).toString('hex')}`;
                        surface.bootstrapSecret = crypto.randomBytes(32).toString('hex');
                    }
                }
            } else if (msg.status === 'failed') {
                pane._pendingNavId = null;
                pane._pendingUrl = null;
                hostIpcRouter.surfaceTracker.failNavigation(surfaceId);
            }
        }

        if (win) {
            // Do not emit public window-level load-status for internal framework panes (__lotus_select_overlay, etc.)
            if (!paneId || !paneId.startsWith('__lotus_')) {
                win.emit('load-status', msg.status, paneId);
            }
            if (pane) pane.emit('load-status', msg.status);
        }
        return;
    }

    if (msg.event === 'title-changed') {
        if (win) {
            if (!paneId || !paneId.startsWith('__lotus_')) {
                win.emit('title-changed', msg.title, paneId);
            }
            const pane = win.panes.get(paneId);
            if (pane) pane.emit('title-changed', msg.title);
        }
        return;
    }

    if (msg.event === 'ready-to-show') {
        if (win) {
            win.emit('ready-to-show');
            win.emit('frame-ready'); // backward-compat alias
        }
        return;
    }

    if (msg.event === 'remote-frame-composited') {
        if (win && paneId) {
            const pane = win.panes.get(paneId);
            if (pane) pane.emit('remote-frame-composited', msg.pub_seq);
        }
        return;
    }

    if (msg.event === 'window-closed') {
        if (win) {
            for (const [p] of win.panes.entries()) {
                const surfaceId = `${windowId}:${p}`;
                hostIpcRouter.surfaceTracker.removeSurface(surfaceId);
                globalPackers.delete(surfaceId);
                globalUnpackers.delete(surfaceId);
            }
            globalPackers.delete(windowId);
            globalUnpackers.delete(windowId);
            eventQueue.delete(windowId);
            windows.delete(windowId);
            win.emit('close');
            win.emit('closed');
        }
        if (windows.size === 0) {
            if (globalApp && typeof globalApp.quit === 'function') {
                globalApp.quit();
            }
        }
        return;
    }

    if (msg.event === 'moved') {
        if (win) win.emit('moved', { x: msg.x, y: msg.y });
        return;
    }

    if (msg.event === 'focused') {
        if (win) win.emit('focus');
        return;
    }

    if (msg.event === 'unfocused') {
        if (win) win.emit('blur');
        return;
    }

    if (msg.event === 'file-hover') {
        if (win) win.emit('file-hover', { path: msg.path });
        return;
    }

    if (msg.event === 'file-hover-cancelled') {
        if (win) win.emit('file-hover-cancelled');
        return;
    }

    if (msg.event === 'file-drop') {
        if (win) win.emit('file-drop', { path: msg.path });
        return;
    }

    if (msg.event === 'resized') {
        if (win) {
            if (typeof msg.maximized === 'boolean') {
                win.maximized = msg.maximized;
            }
            if (msg.logicalWidth && msg.logicalHeight) {
                win._logicalWidth = msg.logicalWidth;
                win._logicalHeight = msg.logicalHeight;
                if (msg.width && msg.logicalWidth > 0) {
                    win._scaleFactor = msg.width / msg.logicalWidth;
                }
            }
            const payload = {
                width: msg.width,
                height: msg.height,
                logicalWidth: msg.logicalWidth,
                logicalHeight: msg.logicalHeight,
                maximized: win.maximized
            };
            
            // Resize throttle: emit immediately (leading edge), then at most once
            // per THROTTLE_MS during active resizing, plus a final flush when resizing stops.
            const THROTTLE_MS = 25;
            const now = Date.now();
            
            win._pendingResize = payload;
            clearTimeout(win._resizeFlushTimer);
            
            if (now - (win._lastResizeEmitTime || 0) >= THROTTLE_MS) {
                win._lastResizeEmitTime = now;
                win.emit('resize', payload);
                win.emit('resized', payload); // backward-compat alias
                win._pendingResize = null;
            }
            
            win._resizeFlushTimer = setTimeout(() => {
                if (win._pendingResize) {
                    win._lastResizeEmitTime = Date.now();
                    win.emit('resize', win._pendingResize);
                    win.emit('resized', win._pendingResize);
                    win._pendingResize = null;
                }
            }, THROTTLE_MS);
        }
        return;
    }

    // Legacy IPC Message routing (plain array)
    if (Array.isArray(msg)) {
        // Check if it's a batch message (array of [channel, data])
        msg.forEach(m => {
            if (Array.isArray(m) && m.length === 2) {
                if (m[0] === 'lotus:set-drag-regions') {
                    if (win) {
                        win.updateDragRegions(m[1]);
                    }
                } else {
                    // Pass the full clientId (windowId:paneId) to allow targeted replies
                    // in IpcMain.handle() if this is an invoke() call.
                    const clientId = msg.pane_id ? `${msg.window_id}:${msg.pane_id}` : msg.window_id;
                    ipcMain.emit(m[0], m[1], clientId);
                }
            }
        });
        return;
    }
}

const { Anchor, LayoutScope, LayoutBuilder } = require('./lib/layout.js');
const Pane = require('./lib/pane.js')({ hostIpcRouter });

const ServoWindow = require('./lib/window.js')({
    appState: {
        get ipcServerPort() { return ipcServerPort; },
        get globalApp() { return globalApp; },
        get vfsInitialized() { return vfsInitialized; },
        get systemTheme() { return systemTheme; },
        set systemTheme(v) { systemTheme = v; },
        initVfs: (opts) => module.exports.app.initVfs(opts),
    },
    ensureApp,
    createWindow,
    windows,
    eventQueue,
    processEvent,
    globalPackers,
    globalUnpackers,
    msgpackr,
    Pane,
    hostIpcRouter,
    validatePlatformSecurityIsolation,
});

module.exports = {
    ServoWindow,
    LayoutBuilder,
    Anchor,
    ipcMain,
    resolveScreenCastPick,
    respawnCrashedSurface,
    showHostCrashChrome,
    app: {
        quit: () => {
            if (globalApp && typeof globalApp.quit === 'function') {
                globalApp.quit();
            }
            const fallbackTimer = setTimeout(() => {
                if (globalApp && typeof globalApp.exit === 'function') {
                    globalApp.exit(0);
                } else {
                    process.exit(0);
                }
            }, 1000);
            if (fallbackTimer && typeof fallbackTimer.unref === 'function') {
                fallbackTimer.unref();
            }
        },
        exit: (code = 0) => {
            if (globalApp && typeof globalApp.exit === 'function') {
                globalApp.exit(code);
            } else {
                process.exit(code);
            }
        },
        warmup: ensureApp,
        getSystemTheme: () => {
            if (process.platform === 'linux') {
                const detected = detectLinuxThemeNode();
                if (detected) {
                    systemTheme = detected;
                    return systemTheme;
                }
            }
            if (globalApp && typeof globalApp.getSystemTheme === 'function') {
                systemTheme = globalApp.getSystemTheme();
            }
            return systemTheme;
        },
        initVfs: (options = {}) => {
            ensureApp();
            const required = !!(options?.required || (typeof globalThis !== 'undefined' && globalThis.__LOTUS_ENCRYPTED_BUILD__));
            if (globalApp) {
                const initialized = globalApp.initVfs();
                if (initialized) {
                    vfsInitialized = true;
                } else if (required) {
                    throw new Error(
                        'Fatal: Encrypted VFS initialization is required for this build, ' +
                        'but VFS sections/resources were not found in the executable.'
                    );
                }
                return !!initialized;
            }
            if (required) {
                throw new Error(
                    'Fatal: Encrypted VFS initialization is required for this build, ' +
                    'but native application core is unavailable.'
                );
            }
            return false;
        },
        isVfsInitialized: () => vfsInitialized,
        validatePlatformSecurityIsolation,
        detectLinuxThemeNode,
        originDerivation: require('./origin_derivation.js'),
        hostIpcPolicy,
        hostIpcRouter,
        registerSurfacePolicy,
        register_surface_policy: registerSurfacePolicy,
        dispatchToSurface,
        dispatch_to_surface: dispatchToSurface,
        getIpcPort: () => ipcServerPort,
        setNestConfig: (cfg = {}) => {
            if (typeof nativeSetNestConfig === 'function') {
                nativeSetNestConfig(JSON.stringify(cfg || {}));
            }
        },
    },
    setNestConfig: (cfg = {}) => {
        if (typeof nativeSetNestConfig === 'function') {
            nativeSetNestConfig(JSON.stringify(cfg || {}));
        }
    },
    validatePlatformSecurityIsolation,
    detectLinuxThemeNode,
    originDerivation: require('./origin_derivation.js'),
    hostIpcPolicy,
    hostIpcRouter,
    registerHostRegistry,
    resetHostRegistry,
    registerSurfacePolicy,
    register_surface_policy: registerSurfacePolicy,
    dispatchToSurface,
    dispatch_to_surface: dispatchToSurface,
    getIpcPort: () => ipcServerPort,
    warmup: ensureApp,
    exit: (code = 0) => {
        if (globalApp && typeof globalApp.exit === 'function') {
            globalApp.exit(code);
        } else {
            process.exit(code);
        }
    },
};
