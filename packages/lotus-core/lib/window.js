//! ServoWindow wrapper for @lotus-gui/core.

const EventEmitter = require('events');
const fs = require('fs');
const path = require('path');
const crypto = require('node:crypto');
const { Anchor, LayoutBuilder } = require('./layout.js');

module.exports = function createServoWindowClass({
    appState,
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
}) {
    // appState provides live getters for ipcServerPort and globalApp
    const isProfiling = process.argv.includes('--profile');
    const MSG_TYPE_DATA = 0x02;
    const MSG_TYPE_CHUNK = 0x03;
function parseOverlayResize(resizable) {
    const edgeMap = {
        left: 1,
        right: 2,
        top: 4,
        bottom: 8,
        west: 1,
        east: 2,
        north: 4,
        south: 8,
    };
    const anchorMap = {
        'top-left': 0,
        'top-right': 1,
        'bottom-left': 2,
        'bottom-right': 3,
    };
    if (!resizable) {
        return { edges: 0, anchor: 0, minW: 32, minH: 32, maxW: null, maxH: null };
    }
    let edges = 0;
    let anchor = 0;
    let minW = 32;
    let minH = 32;
    let maxW = null;
    let maxH = null;
    if (resizable === true) {
        edges = 15;
    } else if (typeof resizable === 'object') {
        const list = Array.isArray(resizable.edges) ? resizable.edges : null;
        if (list && list.length) {
            for (const e of list) {
                edges |= edgeMap[String(e).toLowerCase()] || 0;
            }
        } else {
            edges = 15;
        }
        if (resizable.anchor) {
            anchor = anchorMap[String(resizable.anchor).toLowerCase()] ?? 0;
        }
        if (resizable.minWidth != null) minW = Math.max(32, Math.floor(Number(resizable.minWidth)));
        if (resizable.minHeight != null) minH = Math.max(32, Math.floor(Number(resizable.minHeight)));
        if (resizable.maxWidth != null) maxW = Math.floor(Number(resizable.maxWidth));
        if (resizable.maxHeight != null) maxH = Math.floor(Number(resizable.maxHeight));
    }
    return { edges, anchor, minW, minH, maxW, maxH };
}

class ServoWindow extends EventEmitter {
    constructor(options = {}) {
        super();
        ensureApp();

        if (typeof options === 'string') {
            options = { initialUrl: options };
        }

        // Normalize Electron-style 'frame: false' to Lotus-style 'frameless: true'.
        // The underlying Rust option is 'frameless'; 'frame' is silently ignored otherwise.
        if (options.frame !== undefined && options.frameless === undefined) {
            options = { ...options, frameless: !options.frame };
            delete options.frame;
        }

        const defaultOptions = {
            width: 1024,
            height: 768,
            maximized: false,
            fullscreen: false,
            title: "Lotus",
            resizable: true,
            frameless: false,
            alwaysOnTop: false,
            restoreState: true,
            root: undefined,
            index: 'index.html',
            transparent: false,
            cornerRadius: undefined,
            visible: true,
            autoResizeMain: true,
            panes: []
        };

        const finalOptions = { ...defaultOptions, ...options };

        if (finalOptions.root) {
            // Validate root path
            const path = require('path');
            if (!path.isAbsolute(finalOptions.root)) {
                console.warn(`[Lotus] Warning: 'root' path should be absolute: ${finalOptions.root}`);
                finalOptions.root = path.resolve(finalOptions.root);
            }

            // Force POSIX-style paths
            finalOptions.root = finalOptions.root.replace(/\\/g, '/');

            // If using root, initialUrl is automatically set to our custom protocol
            finalOptions.initialUrl = `lotus-resource://localhost/${finalOptions.index}`;
        }
        
        // If the user provided panes, ensure they are in the format Rust expects
        if (finalOptions.panes && Array.isArray(finalOptions.panes) && finalOptions.panes.length > 0) {
            finalOptions.panes = finalOptions.panes.map(p => ({
                ...p,
                id: p.id,
                url: p.url || 'about:blank',
                x: p.x || 0,
                y: p.y || 0,
                width: p.width || 0,
                height: p.height || 0,
                zIndex: p.zIndex || 0,
                visible: p.visible !== false,
                anchor: p.anchor !== undefined ? p.anchor : Anchor.None,
                dockOrder: p.dockOrder || 0
            }));
        } else {
            // UNIFIED PIPELINE: A single window is just a multi-pane layout with 1 Fill pane ('main').
            finalOptions.panes = [{
                id: 'main',
                url: finalOptions.initialUrl || 'about:blank',
                x: 0,
                y: 0,
                width: finalOptions.width || 0,
                height: finalOptions.height || 0,
                zIndex: 0,
                visible: true,
                anchor: finalOptions.autoResizeMain ? Anchor.Fill : Anchor.None,
                dockOrder: 0,
                sandbox: finalOptions.sandbox,
                secure: finalOptions.secure,
                isolated: finalOptions.isolated,
                allowedChannels: finalOptions.allowedChannels,
                trustedOrigins: finalOptions.trustedOrigins,
            }];
        }

        // Parse & normalize scrollbars options
        let scrollbarsEnabled = true;
        let scrollbarTheme = 'auto';
        let scrollbarAutoHide = true;
        let scrollbarWidth = 8;

        if (finalOptions.scrollbars === false) {
            scrollbarsEnabled = false;
        } else if (typeof finalOptions.scrollbars === 'object' && finalOptions.scrollbars !== null) {
            if (finalOptions.scrollbars.enabled === false) {
                scrollbarsEnabled = false;
            }
            if (finalOptions.scrollbars.theme) scrollbarTheme = String(finalOptions.scrollbars.theme);
            if (finalOptions.scrollbars.autoHide !== undefined) scrollbarAutoHide = Boolean(finalOptions.scrollbars.autoHide);
            if (finalOptions.scrollbars.width !== undefined) scrollbarWidth = Math.max(2, parseInt(finalOptions.scrollbars.width, 10) || 8);
        }

        finalOptions.scrollbarsEnabled = scrollbarsEnabled;
        finalOptions.scrollbarTheme = scrollbarTheme;
        finalOptions.scrollbarAutoHide = scrollbarAutoHide;
        finalOptions.scrollbarWidth = scrollbarWidth;

        if (typeof globalThis !== 'undefined' && globalThis.__LOTUS_ENCRYPTED_BUILD__ && !appState.vfsInitialized) {
            appState.initVfs({ required: true });
        }

        validatePlatformSecurityIsolation(finalOptions);
        if (Array.isArray(finalOptions.panes)) {
            for (const p of finalOptions.panes) {
                if (p && typeof p === 'object') {
                    validatePlatformSecurityIsolation(p);
                }
            }
        }

        let rustOptions = { ...finalOptions };
        if (rustOptions.layout && typeof rustOptions.layout === 'object') {
            rustOptions = { ...rustOptions, layout: JSON.stringify(rustOptions.layout) };
        }

        this.handle = createWindow(rustOptions);
        this.id = this.handle.getId();
        
        // Initialize the event queue for this window immediately.
        // This ensures that all events arriving during the constructor are queued
        // until the setImmediate drain at the end, allowing the caller to attach 
        // listeners before any events fire.
        if (!eventQueue.has(this.id)) eventQueue.set(this.id, []);

        this.panes = new Map();
        this._batchQueue = [];
        this._batchBytes = 0;
        this._paneBatchQueues = new Map();
        this._paneBatchBytes = new Map();
        this._batchTimer = null;
        this._layoutBatchDepth = 0;
        this._layoutBatchQueue = [];
        this._layout = finalOptions.layout || null;

        
        // Register all panes created atomically with the window
        if (finalOptions.panes) {
            finalOptions.panes.forEach(p => {
                this.panes.set(p.id, new Pane(this, p.id, p.visible !== false));
            });
        }

        if (!this.panes.has('main')) {
            const mainPane = new Pane(this, 'main', true);
            mainPane._layout = {
                anchor: Anchor.Fill,
                x: 0,
                y: 0,
                width: finalOptions.width || 0,
                height: finalOptions.height || 0,
                zIndex: 0,
                dockOrder: 0,
            };
            this.panes.set('main', mainPane);
        }

        this._logicalWidth = finalOptions.width;
        this._logicalHeight = finalOptions.height;
        this.maximized = Boolean(finalOptions.maximized);
        this._selectOverlayReady = false;
        this._pendingSelectPayload = null;

        let initialSelectTheme = 'auto';
        if (finalOptions.selectMenu && finalOptions.selectMenu.theme !== undefined) {
            initialSelectTheme = finalOptions.selectMenu.theme;
        } else if (appState.globalApp && typeof appState.globalApp.getSystemTheme === 'function') {
            appState.systemTheme = appState.globalApp.getSystemTheme();
        }

        this.selectMenuOptions = Object.assign({
            enabled: true,
            url: 'lotus-resource://localhost/select-menu.html',
            css: '',
            theme: initialSelectTheme
        }, finalOptions.selectMenu || {});

        // Pre-warm the system select overlay pane if enabled
        if (this.selectMenuOptions.enabled !== false) {
            this.createPane('__lotus_select_overlay', {
                url: this.selectMenuOptions.url,
                x: 0,
                y: 0,
                width: 200,
                height: 100,
                zIndex: 2147483647,
                visible: false
            });
        }

        this._allowedChannels = finalOptions.allowedChannels || ['vault', 'telemetry'];
        this._trustedOrigins = finalOptions.trustedOrigins || [];
        this._finalOptions = finalOptions;

        // Register each pane as a distinct surface in HostSurfaceTracker
        const panesToTrack = finalOptions.panes || [];

        panesToTrack.forEach(p => {
            const surfaceId = `${this.id}:${p.id}`;
            const paneObj = this.panes.get(p.id);
            const isSecure = !p.id.startsWith('__lotus_') && (p.sandbox === true || p.secure === true || (p.sandbox !== false && p.secure !== false && (finalOptions.sandbox === true || finalOptions.secure === true)));
            const isIsolated = isSecure && (p.isolated === true || (p.isolated !== false && finalOptions.isolated === true));
            const paneChannels = Array.from(p.allowedChannels || this._allowedChannels || []);
            const paneOrigins = Array.from(p.trustedOrigins || this._trustedOrigins || []);
            if (paneObj) {
                paneObj.surfaceId = surfaceId;
                paneObj.isIsolated = isIsolated;
                paneObj._allowedChannels = paneChannels;
                paneObj._trustedOrigins = paneOrigins;
                if (p.url) paneObj._url = p.url;
                // Seed layout from declarative options so setSize can see the real anchor.
                // (createPane does this for late-added panes; constructor-registered ones need it too.)
                paneObj._layout = {
                    anchor: p.anchor !== undefined ? p.anchor : Anchor.None,
                    x: p.x || 0,
                    y: p.y || 0,
                    width: p.width || 0,
                    height: p.height || 0,
                    zIndex: p.zIndex || 0,
                    dockOrder: p.dockOrder || 0,
                };
            }

            hostIpcRouter.surfaceTracker.createSurface(surfaceId, {
                secure: isSecure,
                allowedChannels: paneChannels,
                trustedOrigins: paneOrigins
            });

            const initNavId = `nav-init-${crypto.randomBytes(8).toString('hex')}`;
            if (paneObj) {
                paneObj._pendingNavId = initNavId;
                paneObj._pendingUrl = p.url || 'about:blank';
            }
            hostIpcRouter.surfaceTracker.startNavigation(surfaceId, initNavId, p.url || 'about:blank');
        });

        windows.set(this.id, this);

        // Drain any events that arrived while we were in the constructor.
        // Deferring this to the next tick ensures the constructor has returned
        // and the application has had a chance to attach its listeners (e.g. win.on('ready')).
        if (eventQueue.has(this.id)) {
            setImmediate(() => {
                const pending = eventQueue.get(this.id);
                if (pending) {
                    if (isProfiling) console.log(`[PROFILE] Draining ${pending.length} pending events for window ${this.id}`);
                    pending.forEach(msg => processEvent(this, msg));
                }
                eventQueue.delete(this.id);
            });
        }
    }

    /** Backward compatibility: loadUrl targets the 'main' pane */
    loadUrl(url) {
        const main = this.panes.get('main');
        if (main) main.loadUrl(url);
    }

    /** Create a new named pane */
    createPane(id, options = {}) {
        validatePlatformSecurityIsolation(options);
        if (this.panes.has(id)) {
            throw new Error(`Pane with id '${id}' already exists`);
        }
        const { url = 'about:blank', x = 0, y = 0, width = 0, height = 0, zIndex = 0, anchor = 0, dockOrder = 0, visible = true, pointerPassthrough = false, preloadScript = null } = options;
        const isInternalPane = id.startsWith('__lotus_');
        const isSecure = !isInternalPane && (options.sandbox === true || options.secure === true || (options.sandbox !== false && options.secure !== false && this._finalOptions && (this._finalOptions.sandbox === true || this._finalOptions.secure === true)));
        const isIsolated = isSecure && (options.isolated === true || (options.isolated !== false && this._finalOptions && this._finalOptions.isolated === true));
        const surfaceId = `${this.id}:${id}`;

        const pane = new Pane(this, id, visible);
        pane.surfaceId = surfaceId;
        pane.isRemote = isSecure;
        pane.isIsolated = isIsolated;
        pane.autoRespawn = options.autoRespawn === true;
        pane.autoRespawnMaxAttempts = Number.isFinite(options.autoRespawnMaxAttempts)
            ? Math.max(1, Math.floor(options.autoRespawnMaxAttempts))
            : 3;
        pane._autoRespawnFailures = 0;
        pane._url = url;
        pane._allowedChannels = Array.from(
            options.allowedChannels || this._allowedChannels || ['vault', 'telemetry']
        );
        pane._trustedOrigins = Array.from(
            options.trustedOrigins || this._trustedOrigins || []
        );
        pane._layout = {
            anchor,
            x,
            y,
            width,
            height,
            zIndex,
            dockOrder,
        };

        hostIpcRouter.surfaceTracker.createSurface(surfaceId, {
            secure: isSecure,
            allowedChannels: pane._allowedChannels,
            trustedOrigins: pane._trustedOrigins
        });

        const initNavId = `nav-init-${crypto.randomBytes(8).toString('hex')}`;
        pane._pendingNavId = initNavId;
        pane._pendingUrl = url;
        hostIpcRouter.surfaceTracker.startNavigation(surfaceId, initNavId, url);

        this.handle.createPane(id, url, x, y, width, height, zIndex, anchor, dockOrder, visible, preloadScript || null);

        this.panes.set(id, pane);
        if (pointerPassthrough) {
            pane.setPassthrough(true);
        }

        return pane;
    }

    /**
     * Create an external app pane (nested zero-copy Wayland + Xwayland game surface).
     * @param {string} id Unique pane identifier
     * @param {object} options External app options: command, args, anchor, zIndex, width, height, etc.
     * @param {'dock' | { width: number, height: number }} [options.clientSizing] Default `'dock'`: client buffer tracks dock setRect.
     * @param {'sgsr' | 'bilinear'} [options.clientUpscale] Upscale decoupled clients into a larger dock (SGSR when buffer is smaller).
     * @param {boolean | { edges?: string[], anchor?: string, minWidth?: number, minHeight?: number }} [options.resizable] Host edge resize (no chrome).
     */
    createExternalAppPane(id, options = {}) {
        if (!this.handle) throw new Error("Window not created yet");
        if (this.panes.has(id)) {
            throw new Error(`Pane '${id}' already exists on window '${this.id}'`);
        }

        const visible = options.visible !== undefined ? options.visible : true;
        const pane = new Pane(this, id, visible);
        pane.anchor = options.anchor !== undefined ? options.anchor : Anchor.Fill;
        pane.zIndex = options.zIndex !== undefined ? options.zIndex : 0;
        pane.dockOrder = options.dockOrder !== undefined ? options.dockOrder : 0;
        pane.isExternal = true;

        const command = options.command || 'vkcube';
        const args = Array.isArray(options.args) ? options.args : [];
        const x = options.x || 0;
        const y = options.y || 0;
        const width = options.width || this._logicalWidth || 800;
        const height = options.height || this._logicalHeight || 600;

        const dbus = options.dbus || {};
        const dbusNotifications =
            options.dbusNotifications || dbus.notifications || 'off';
        const dbusNotificationApps = Array.isArray(options.dbusNotificationApps)
            ? options.dbusNotificationApps
            : Array.isArray(dbus.notificationApps)
              ? dbus.notificationApps
              : [];
        // Spawn-env bag merged into Command::env — never put secrets on argv.
        const env =
            options.env && typeof options.env === 'object' && !Array.isArray(options.env)
                ? options.env
                : {};
        const sizing = options.clientSizing;
        let followDock = true;
        let clientWidth = null;
        let clientHeight = null;
        if (sizing && typeof sizing === 'object' && sizing.width != null && sizing.height != null) {
            followDock = false;
            clientWidth = Math.max(32, Math.floor(Number(sizing.width) || width));
            clientHeight = Math.max(32, Math.floor(Number(sizing.height) || height));
        } else if (options.clientFollowsDock === false) {
            followDock = false;
            clientWidth = Math.max(32, Math.floor(width));
            clientHeight = Math.max(32, Math.floor(height));
        }
        const clientUpscaleSgsr = options.clientUpscale === 'sgsr';
        const resize = parseOverlayResize(options.resizable);
        const matchAppId =
            typeof options.matchAppId === 'string' && options.matchAppId.trim()
                ? options.matchAppId.trim()
                : null;
        const keepAliveWhenHidden = !!options.keepAliveWhenHidden;
        const gameModeTouch = !!options.gameModeTouch;
        const audioTag = options.audioTag && typeof options.audioTag === 'object' ? options.audioTag : null;
        const mediaRole =
            audioTag && typeof audioTag.mediaRole === 'string' && audioTag.mediaRole.trim()
                ? audioTag.mediaRole.trim()
                : null;
        const applicationId =
            audioTag && typeof audioTag.applicationId === 'string' && audioTag.applicationId.trim()
                ? audioTag.applicationId.trim()
                : null;

        if (typeof this.handle.createExternalAppPane === 'function') {
            this.handle.createExternalAppPane(
                id,
                command,
                args,
                x,
                y,
                width,
                height,
                pane.zIndex,
                pane.anchor,
                pane.dockOrder,
                visible,
                dbusNotifications,
                dbusNotificationApps,
                env,
                followDock,
                clientWidth,
                clientHeight,
                clientUpscaleSgsr,
                resize.edges,
                resize.anchor,
                resize.minW,
                resize.minH,
                resize.maxW,
                resize.maxH,
                matchAppId,
                keepAliveWhenHidden,
                gameModeTouch,
                mediaRole,
                applicationId
            );
        } else {
            console.warn('[lotus-nest] createExternalAppPane not supported on this platform');
        }

        pane._externalFollowsDock = followDock;
        pane._externalClientSize =
            followDock ? null : { width: clientWidth, height: clientHeight };
        pane.keepAliveWhenHidden = keepAliveWhenHidden;
        pane.gameModeTouch = gameModeTouch;
        this.panes.set(id, pane);
        if (options.pointerPassthrough) {
            pane.setPassthrough(true);
        }
        return pane;
    }

    getNestedWaylandInfo() {
        if (!this.handle || typeof this.handle.getNestedWaylandInfo !== 'function') {
            return null;
        }
        return this.handle.getNestedWaylandInfo() || null;
    }

    hasCookies(url, names = []) {
        if (!this.handle || typeof this.handle.hasCookies !== 'function') {
            return {};
        }
        return this.handle.hasCookies(String(url), Array.isArray(names) ? names.map(String) : []);
    }

    setPaneKeepAliveWhenHidden(paneId, enabled) {
        const pane = this.panes.get(paneId);
        if (pane) pane.setKeepAliveWhenHidden(enabled);
        else _callNapiOptional(this.handle, 'setPaneKeepAliveWhenHidden', paneId, !!enabled);
    }

    setPaneGameModeTouch(paneId, enabled) {
        const pane = this.panes.get(paneId);
        if (pane) pane.setGameModeTouch(enabled);
        else _callNapiOptional(this.handle, 'setPaneGameModeTouch', paneId, !!enabled);
    }

    sendPaneActivityHeartbeat(paneId, x = 8, y = 8) {
        _callNapiOptional(this.handle, 'sendPaneActivityHeartbeat', paneId, Number(x) || 0, Number(y) || 0);
    }

    /**
     * Set input mode: true = Game mode (pass-through to Wayland/X11 app), false = HUD mode (interact with webview).
     * Nest-ready check runs on the winit loop so it is safe to call immediately after createExternalAppPane.
     * @param {boolean} enabled
     */
    setGameMode(enabled) {
        if (this.handle && typeof this.handle.setGameMode === 'function') {
            this.handle.setGameMode(!!enabled);
        }
    }

    /**
     * Suspend physical pad grab while Steam/DE OSK is open (Steam Input needs the pad).
     * @param {boolean} active
     */
    setOskActive(active) {
        if (this.handle && typeof this.handle.setOskActive === 'function') {
            this.handle.setOskActive(!!active);
        }
    }

    /**
     * Host nest upscaler / RCAS config.
     * @returns {{ mode: 'off'|'sgsr'|'asgsr'|'fsr1'|'anime4k', sharpenRcas: boolean, sgsrEdgeThreshold: number, sgsrEdgeSharpness: number, sgsrUseEdgeDirection: boolean, asgsrVarianceFloor: number, asgsrVarianceCeil: number, asgsrDiagWeight: number, asgsrDitherAmp: number, asgsrTangentShift: number, asgsrEdgeSharpness: number, rcasSharpnessStops: number }}
     */
    getHostUpscale() {
        const fallback = {
            mode: 'off',
            sharpenRcas: false,
            sgsrEdgeThreshold: 8 / 255,
            sgsrEdgeSharpness: 2,
            sgsrUseEdgeDirection: true,
            asgsrVarianceFloor: 0.02,
            asgsrVarianceCeil: 0.065,
            asgsrDiagWeight: 0.4,
            asgsrDitherAmp: 0.3,
            asgsrTangentShift: 0.35,
            asgsrEdgeSharpness: 0.35,
            asgsrPerceptualNoise: true,
            asgsrPerceptualNoiseAmp: 0.03,
            rcasSharpnessStops: 0.15,
            anime4kMode: 'a',
            anime4kTier: 'm',
            anime4kPlusA: false,
        };
        if (!this.handle || typeof this.handle.getHostUpscale !== 'function') {
            return fallback;
        }
        try {
            const raw = this.handle.getHostUpscale();
            return typeof raw === 'string' ? JSON.parse(raw) : raw;
        } catch (_) {
            return fallback;
        }
    }

    /**
     * Apply host upscaler / RCAS (shaders link lazily on first use).
     * @param {object} cfg
     * @param {'off'|'sgsr'|'asgsr'|'fsr1'|'anime4k'} [cfg.mode]
     * @param {boolean} [cfg.sharpenRcas]
     * @param {number} [cfg.sgsrEdgeThreshold] 0–1 (or >1 as /255)
     * @param {number} [cfg.sgsrEdgeSharpness]
     * @param {boolean} [cfg.sgsrUseEdgeDirection]
     * @param {number} [cfg.asgsrVarianceFloor]
     * @param {number} [cfg.asgsrVarianceCeil]
     * @param {number} [cfg.asgsrDiagWeight]
     * @param {number} [cfg.asgsrDitherAmp]
     * @param {number} [cfg.asgsrTangentShift]
     * @param {number} [cfg.asgsrEdgeSharpness]
     * @param {boolean} [cfg.asgsrPerceptualNoise]
     * @param {number} [cfg.asgsrPerceptualNoiseAmp]
     * @param {number} [cfg.rcasSharpnessStops]
     * @param {'a'|'b'|'c'} [cfg.anime4kMode]
     * @param {'s'|'m'|'l'|'vl'|'ul'} [cfg.anime4kTier]
     * @param {boolean} [cfg.anime4kPlusA]
     */
    setHostUpscale(cfg = {}) {
        if (!this.handle || typeof this.handle.setHostUpscale !== 'function') return;
        if (typeof cfg === 'string') {
            try {
                cfg = JSON.parse(cfg);
            } catch (_) {
                cfg = {};
            }
        }
        const cur = this.getHostUpscale();
        let threshold = cfg.sgsrEdgeThreshold != null ? Number(cfg.sgsrEdgeThreshold) : cur.sgsrEdgeThreshold;
        if (Number.isFinite(threshold) && threshold > 1) threshold = threshold / 255;
        const numOr = (v, fallback) => {
            const n = Number(v);
            return Number.isFinite(n) ? n : fallback;
        };
        const payload = {
            mode: cfg.mode != null ? String(cfg.mode) : cur.mode,
            sharpenRcas: cfg.sharpenRcas != null ? !!cfg.sharpenRcas : !!cur.sharpenRcas,
            sgsrEdgeThreshold: threshold,
            sgsrEdgeSharpness:
                cfg.sgsrEdgeSharpness != null ? Number(cfg.sgsrEdgeSharpness) : cur.sgsrEdgeSharpness,
            sgsrUseEdgeDirection:
                cfg.sgsrUseEdgeDirection != null
                    ? !!cfg.sgsrUseEdgeDirection
                    : !!cur.sgsrUseEdgeDirection,
            asgsrVarianceFloor: numOr(
                cfg.asgsrVarianceFloor != null ? cfg.asgsrVarianceFloor : cur.asgsrVarianceFloor,
                0.02
            ),
            asgsrVarianceCeil: numOr(
                cfg.asgsrVarianceCeil != null ? cfg.asgsrVarianceCeil : cur.asgsrVarianceCeil,
                0.065
            ),
            asgsrDiagWeight: numOr(
                cfg.asgsrDiagWeight != null ? cfg.asgsrDiagWeight : cur.asgsrDiagWeight,
                0.4
            ),
            asgsrDitherAmp: numOr(
                cfg.asgsrDitherAmp != null ? cfg.asgsrDitherAmp : cur.asgsrDitherAmp,
                0.3
            ),
            asgsrTangentShift: numOr(
                cfg.asgsrTangentShift != null ? cfg.asgsrTangentShift : cur.asgsrTangentShift,
                0.35
            ),
            asgsrEdgeSharpness: numOr(
                cfg.asgsrEdgeSharpness != null ? cfg.asgsrEdgeSharpness : cur.asgsrEdgeSharpness,
                0.35
            ),
            asgsrPerceptualNoise:
                cfg.asgsrPerceptualNoise != null
                    ? !!cfg.asgsrPerceptualNoise
                    : cur.asgsrPerceptualNoise !== false,
            asgsrPerceptualNoiseAmp: numOr(
                cfg.asgsrPerceptualNoiseAmp != null
                    ? cfg.asgsrPerceptualNoiseAmp
                    : cur.asgsrPerceptualNoiseAmp,
                0.03
            ),
            rcasSharpnessStops:
                cfg.rcasSharpnessStops != null ? Number(cfg.rcasSharpnessStops) : cur.rcasSharpnessStops,
        };
        // Rust HostUpscaleConfig uses snake_case and serde aliases. Map all fields cleanly.
        const rustPayload = {
            mode: payload.mode,
            sharpen_rcas: payload.sharpenRcas,
            sgsr_edge_threshold: payload.sgsrEdgeThreshold,
            sgsr_edge_sharpness: payload.sgsrEdgeSharpness,
            sgsr_use_edge_direction: payload.sgsrUseEdgeDirection,
            asgsr_variance_floor: payload.asgsrVarianceFloor,
            asgsr_variance_ceil: payload.asgsrVarianceCeil,
            asgsr_diag_weight: payload.asgsrDiagWeight,
            asgsr_dither_amp: payload.asgsrDitherAmp,
            asgsr_tangent_shift: payload.asgsrTangentShift,
            asgsr_edge_sharpness: payload.asgsrEdgeSharpness,
            asgsr_perceptual_noise: payload.asgsrPerceptualNoise,
            asgsr_perceptual_noise_amp: payload.asgsrPerceptualNoiseAmp,
            rcas_sharpness_stops: payload.rcasSharpnessStops,
            anime4k_mode: cfg.anime4kMode != null ? String(cfg.anime4kMode) : (cur.anime4kMode || 'a'),
            anime4k_tier: cfg.anime4kTier != null ? String(cfg.anime4kTier) : (cur.anime4kTier || 'm'),
            anime4k_plus_a: cfg.anime4kPlusA != null ? !!cfg.anime4kPlusA : !!cur.anime4kPlusA,
        };
        this.handle.setHostUpscale(JSON.stringify(rustPayload));
    }

    /**
     * Apply runtime Atrium input settings (native touch, debounce, rotation, evdev mouse, sensitivity).
     * @param {object} cfg
     */
    setNestInputConfig(cfg = {}) {
        if (!this.handle || typeof this.handle.setNestInputConfig !== 'function') return;
        this.handle.setNestInputConfig(JSON.stringify(cfg || {}));
    }

    /**
     * Push PNG bytes onto the nested Wayland clipboard (`image/png`).
     * @param {Buffer} pngBuffer
     */
    setNestClipboardImage(pngBuffer) {
        if (!this.handle || typeof this.handle.setNestClipboardImage !== 'function') {
            return Promise.resolve(false);
        }
        if (!Buffer.isBuffer(pngBuffer) || pngBuffer.length === 0) {
            return Promise.resolve(false);
        }
        this.handle.setNestClipboardImage(pngBuffer);
        return Promise.resolve(true);
    }

    /**
     * Capture one or more compositor layers (`'game'`, `'game-hud'`, `'full'`) via async PBO readback.
     * @param {{ layers?: Array<'game'|'game-hud'|'full'>, format?: 'rgba8' }} [options]
     * @returns {Promise<{ width: number, height: number, format: 'rgba8', layers: { game?: Buffer, 'game-hud'?: Buffer, full?: Buffer } }>}
     */
    async captureNestFrame(options = {}) {
        if (!this.handle || typeof this.handle.captureNestFrame !== 'function') {
            throw new Error('captureNestFrame not supported on this platform');
        }
        const layers = Array.isArray(options.layers) && options.layers.length > 0
            ? options.layers.map(String)
            : ['game', 'game-hud', 'full'];
        const res = await this.handle.captureNestFrame(layers);
        const outLayers = {};
        if (res.game) outLayers.game = res.game;
        if (res.gameHud) outLayers['game-hud'] = res.gameHud;
        if (res.full) outLayers.full = res.full;
        return {
            width: res.width,
            height: res.height,
            format: 'rgba8',
            layers: outLayers,
        };
    }

    /**
     * Apply runtime frame pacing override ('auto' | 'vrr' | 'fixed').
     * @param {string} policy
     */
    setPacingPolicy(policy = 'auto') {
        if (!this.handle || typeof this.handle.setPacingPolicy !== 'function') return;
        this.handle.setPacingPolicy(String(policy || 'auto'));
    }

    /**
     * Enable or disable the 32x18 compositor probe on the primary game surface.
     * @param {boolean} enabled
     * @param {number} [intervalMs=200]
     */
    setGameActivityProbe(enabled, intervalMs = 200) {
        if (!this.handle || typeof this.handle.setGameActivityProbe !== 'function') return;
        const ms = Number(intervalMs);
        const clamped = Number.isFinite(ms) ? Math.max(100, Math.min(2000, Math.round(ms))) : 200;
        this.handle.setGameActivityProbe(!!enabled, clamped);
    }

    /**
     * Forward overlay D-pad/A/B as arrows/Enter/Esc into this nest pane (TUI apps).
     * Pass null/undefined to clear.
     * @param {string|null|undefined} paneId
     */
    setPadKeyForwardPane(paneId) {
        if (this.handle && typeof this.handle.setPadKeyForwardPane === 'function') {
            this.handle.setPadKeyForwardPane(
                paneId == null || paneId === '' ? null : String(paneId)
            );
        }
    }

    /**
     * Servo tab pane for direct AtriumFocus Nav/Confirm (no Node hop — mouse-parity).
     * Mutually exclusive with setPadKeyForwardPane. Pass null to clear.
     * @param {string|null|undefined} paneId
     */
    setPadSpatialFocusPane(paneId) {
        if (this.handle && typeof this.handle.setPadSpatialFocusPane === 'function') {
            this.handle.setPadSpatialFocusPane(
                paneId == null || paneId === '' ? null : String(paneId)
            );
        }
    }

    /**
     * Register a window-level host hotkey (beats game/pane focus).
     * @param {object} opts
     * @param {string} opts.id Stable action id (emitted as nest:hotkey)
     * @param {string} opts.key W3C KeyboardEvent.code (e.g. "F12", "KeyD")
     * @param {object} [opts.modifiers] { ctrl?, alt?, shift?, super? }
     */
    registerHostHotkey(opts = {}) {
        if (!this.handle || typeof this.handle.registerHostHotkey !== 'function') {
            return;
        }
        const id = opts.id;
        const key = opts.key;
        if (!id || !key) {
            console.warn('[lotus] registerHostHotkey requires { id, key }');
            return;
        }
        const m = opts.modifiers || {};
        let mask = 0;
        if (m.ctrl || m.control) mask |= 1;
        if (m.alt) mask |= 2;
        if (m.shift) mask |= 4;
        if (m.super || m.meta) mask |= 8;
        this.handle.registerHostHotkey(String(id), String(key), mask);
    }

    unregisterHostHotkey(id) {
        if (this.handle && typeof this.handle.unregisterHostHotkey === 'function') {
            this.handle.unregisterHostHotkey(String(id));
        }
    }

    clearHostHotkeys() {
        if (this.handle && typeof this.handle.clearHostHotkeys === 'function') {
            this.handle.clearHostHotkeys();
        }
    }

    /**
     * Borderless fullscreen for the lotus host window itself.
     * @param {boolean} enabled
     */
    setFullscreen(enabled) {
        if (this.handle && typeof this.handle.setFullscreen === 'function') {
            this.handle.setFullscreen(!!enabled);
        }
    }

    /**
     * Convenience alias for accessing the primary 'main' pane.
     */
    get pane() {
        return this.panes.get('main');
    }

    addPane(id, options = {}) {
        return this.createPane(id, options);
    }

    removePane(id) {
        if (id === 'main') {
            throw new Error("Cannot remove the 'main' pane");
        }
        if (this.panes.has(id)) {
            const surfaceId = `${this.id}:${id}`;
            hostIpcRouter.surfaceTracker.removeSurface(surfaceId);
            globalPackers.delete(surfaceId);
            if (globalUnpackers) globalUnpackers.delete(surfaceId);
            this.handle.removePane(id);
            this.panes.delete(id);
        }
    }

    getPane(id) {
        return this.panes.get(id);
    }

    /** Configure GPU Dual-Kawase backdrop blur behind a pane by id. */
    setPaneBackdropBlur(paneId, options) {
        const pane = this.panes.get(paneId);
        if (pane) pane.backdropBlur = options || null;
        if (this.handle && typeof this.handle.setPaneBackdropBlur === 'function') {
            this.handle.setPaneBackdropBlur(String(paneId), options || null);
        }
    }

    _queueLayoutMutation(fn) {
        if (typeof fn === 'function') {
            this._layoutBatchQueue.push(fn);
        }
    }

    _flushLayoutBatch() {
        // Queued mutations (setPaneSize / setSplitWeights / …) already hit NAPI.
        // beginLayoutBatch/endLayoutBatch bracket the flush so Rust recalculates once.
        const queue = this._layoutBatchQueue || [];
        this._layoutBatchQueue = [];
        for (const fn of queue) {
            try {
                fn();
            } catch (e) {
                console.error('[Lotus] layout batch mutation failed:', e);
            }
        }
    }

    batchLayout(fn) {
        this._layoutBatchDepth++;
        if (this._layoutBatchDepth === 1) {
            _callNapiOptional(this.handle, 'beginLayoutBatch');
        }
        try {
            if (typeof fn === 'function') {
                fn();
            }
        } finally {
            this._layoutBatchDepth = Math.max(0, this._layoutBatchDepth - 1);
            if (this._layoutBatchDepth === 0) {
                try {
                    this._flushLayoutBatch();
                } finally {
                    _callNapiOptional(this.handle, 'endLayoutBatch');
                }
            }
        }
    }

    setSplitWeights(splitId, mapOrArray) {
        const payloadJson = JSON.stringify(mapOrArray ?? {});
        const apply = () => _callNapiOptional(this.handle, 'setSplitWeights', splitId, payloadJson);
        if (this._layoutBatchDepth > 0) {
            this._queueLayoutMutation(apply);
        } else {
            apply();
        }
    }

    setSplitSizes(splitId, mapOrArray) {
        const payloadJson = JSON.stringify(mapOrArray ?? {});
        const apply = () => _callNapiOptional(this.handle, 'setSplitSizes', splitId, payloadJson);
        if (this._layoutBatchDepth > 0) {
            this._queueLayoutMutation(apply);
        } else {
            apply();
        }
    }

    _resolveSelectTheme(theme) {
        let t = theme;
        if (t === undefined || t === 'auto' || !t) {
            if (appState.globalApp && typeof appState.globalApp.getSystemTheme === 'function') {
                appState.systemTheme = appState.globalApp.getSystemTheme();
            }
            return appState.systemTheme || 'light';
        }
        if (typeof t === 'object') {
            let base = t.base;
            if (!base || base === 'auto') {
                if (appState.globalApp && typeof appState.globalApp.getSystemTheme === 'function') {
                    appState.systemTheme = appState.globalApp.getSystemTheme();
                }
                base = appState.systemTheme || 'light';
            }
            return { ...t, base };
        }
        return t;
    }

    setSelectMenuTheme(theme) {
        this.selectMenuOptions.theme = theme;
        if (this.panes.has('__lotus_select_overlay')) {
            this.sendToPaneRenderer('__lotus_select_overlay', 'update-theme', {
                theme: this._resolveSelectTheme(this.selectMenuOptions.theme),
                customCss: this.selectMenuOptions.css
            }, true);
        }
    }

    setSelectMenuCss(css) {
        this.selectMenuOptions.css = css || '';
        if (this.panes.has('__lotus_select_overlay')) {
            this.sendToPaneRenderer('__lotus_select_overlay', 'update-theme', {
                theme: this.selectMenuOptions.theme,
                customCss: this.selectMenuOptions.css
            }, true);
        }
    }

    _handleSelectOpen(msg) {
        let defaultPrevented = false;
        const selectEvent = {
            preventDefault: () => { defaultPrevented = true; },
            get defaultPrevented() { return defaultPrevented; },
            id: msg.id,
            paneId: msg.pane_id,
            rect: msg.rect,
            options: msg.options,
            selectedOptions: msg.selectedOptions,
            allowMultiple: msg.allowMultiple,
            submit: (indices) => {
                this.handle.submitSelectControl(msg.id, indices || []);
                this._hideSelectOverlay();
            },
            update: (indices) => {
                this.handle.updateSelectControl(msg.id, indices || []);
            },
            dismiss: () => {
                this.handle.dismissSelectControl(msg.id);
                this._hideSelectOverlay();
            }
        };

        this.emit('select-menu', selectEvent);

        if (defaultPrevented || this.selectMenuOptions.enabled === false) {
            return;
        }

        // Parse configured max-height if specified in theme
        let configuredMaxHeight = 280;
        const theme = this.selectMenuOptions.theme;
        if (theme && typeof theme === 'object' && theme.maxHeight) {
            const parsed = parseInt(theme.maxHeight, 10);
            if (!isNaN(parsed) && parsed > 0) {
                configuredMaxHeight = parsed + 10;
            }
        }

        const targetWidth = Math.max(160, Math.round(msg.rect.width));
        const winHeight = this._logicalHeight || 768;
        const winWidth = this._logicalWidth || 1024;

        // Estimate content height accounting for line wrapping
        // Available width for option text: targetWidth minus horizontal padding/borders/icon
        const availableTextWidth = Math.max(60, targetWidth - 58);
        const charsPerLine = Math.max(8, Math.floor(availableTextWidth / 7.5));
        const baseItemHeight = 28;
        const extraLineHeight = 18;

        let estimatedContentHeight = 0;
        for (const item of (msg.options || [])) {
            if (item.type === 'optgroup') {
                estimatedContentHeight += 24;
                for (const opt of (item.options || [])) {
                    const labelLen = (opt.label || '').length;
                    const lines = Math.max(1, Math.ceil(labelLen / charsPerLine));
                    estimatedContentHeight += baseItemHeight + (lines - 1) * extraLineHeight;
                }
            } else {
                const labelLen = (item.label || '').length;
                const lines = Math.max(1, Math.ceil(labelLen / charsPerLine));
                estimatedContentHeight += baseItemHeight + (lines - 1) * extraLineHeight;
            }
        }
        const estimatedHeight = Math.min(configuredMaxHeight, Math.max(36, estimatedContentHeight + 18));

        let targetX = Math.round(msg.rect.x);
        let targetY = Math.round(msg.rect.y + msg.rect.height);

        let flippedUpwards = false;
        // Check clearance below
        if (targetY + estimatedHeight > winHeight) {
            const roomAbove = msg.rect.y;
            const roomBelow = winHeight - (msg.rect.y + msg.rect.height);
            if (roomAbove > roomBelow) {
                // Flip upwards
                targetY = Math.max(0, Math.round(msg.rect.y - estimatedHeight));
                flippedUpwards = true;
            }
        }

        if (targetX + targetWidth > winWidth) {
            targetX = Math.max(0, winWidth - targetWidth);
        }

        this._activeSelectContext = {
            id: msg.id,
            rect: msg.rect,
            configuredMaxHeight,
            targetWidth,
            targetX,
            flippedUpwards
        };

        const overlay = this.panes.get('__lotus_select_overlay');
        if (overlay) {
            overlay.setRect(targetX, targetY, targetWidth, estimatedHeight);
            overlay.setVisible(true);
            overlay.focus();
        }

        this._pendingSelectPayload = {
            id: msg.id,
            options: msg.options,
            selectedOptions: msg.selectedOptions,
            allowMultiple: msg.allowMultiple,
            theme: this._resolveSelectTheme(this.selectMenuOptions.theme),
            customCss: this.selectMenuOptions.css
        };

        this.sendToPaneRenderer('__lotus_select_overlay', 'populate-select', this._pendingSelectPayload, true);
    }

    _resizeSelectOverlay(measuredHeight, promptId) {
        if (!this._activeSelectContext) return;
        if (promptId && this._activeSelectContext.id !== promptId) return;

        const ctx = this._activeSelectContext;
        const overlay = this.panes.get('__lotus_select_overlay');
        if (!overlay) return;

        const winHeight = this._logicalHeight || 768;
        const winWidth = this._logicalWidth || 1024;
        const maxHeight = ctx.configuredMaxHeight || 280;

        const finalHeight = Math.min(maxHeight, Math.max(36, Math.round(measuredHeight)));

        let targetX = ctx.targetX;
        let targetY = Math.round(ctx.rect.y + ctx.rect.height);
        const targetWidth = ctx.targetWidth;

        const roomBelow = winHeight - (ctx.rect.y + ctx.rect.height);
        const roomAbove = ctx.rect.y;

        if (ctx.flippedUpwards || (targetY + finalHeight > winHeight && roomAbove > roomBelow)) {
            targetY = Math.max(0, Math.round(ctx.rect.y - finalHeight));
            ctx.flippedUpwards = true;
        } else {
            ctx.flippedUpwards = false;
        }

        if (targetX + targetWidth > winWidth) {
            targetX = Math.max(0, winWidth - targetWidth);
        }

        overlay.setRect(targetX, targetY, targetWidth, finalHeight);
    }

    _handleSelectClose(msg) {
        this._hideSelectOverlay();
    }

    _hideSelectOverlay() {
        this._pendingSelectPayload = null;
        this._activeSelectContext = null;
        const overlay = this.panes.get('__lotus_select_overlay');
        if (overlay) {
            overlay.setVisible(false);
        }
    }

    _flushBatches() {
        if (!msgpackr) return;
        
        // Flush main window batch
        if (this._batchQueue.length > 0) {
            const packer = this._getPacker('main');
            const packed = packer.pack(this._batchQueue);
            this._sendRawToRenderer(packed);
            this._batchQueue = [];
            this._batchBytes = 0;
        }
        
        // Flush pane batches
        for (const [paneId, queue] of this._paneBatchQueues.entries()) {
            if (queue.length > 0) {
                const packer = this._getPacker(paneId);
                const packed = packer.pack(queue);
                this._sendRawToPaneRenderer(paneId, packed);
            }
        }
        this._paneBatchQueues.clear();
        this._paneBatchBytes.clear();
        this._batchTimer = null;
    }

    _sendRawToRenderer(packed) {
        const CHUNK_THRESHOLD = 1024 * 1024; // 1MB
        if (packed.length > CHUNK_THRESHOLD) {
            this._chunkAndSend(packed, (chunk) => this.handle.sendToRenderer(chunk));
        } else {
            const header = Buffer.from([MSG_TYPE_DATA]);
            this.handle.sendToRenderer(Buffer.concat([header, packed]));
        }
    }

    _sendRawToPaneRenderer(paneId, packed) {
        const CHUNK_THRESHOLD = 1024 * 1024; // 1MB
        if (packed.length > CHUNK_THRESHOLD) {
            this._chunkAndSend(packed, (chunk) => this.handle.sendToPaneRenderer(paneId, chunk));
        } else {
            const header = Buffer.from([MSG_TYPE_DATA]);
            this.handle.sendToPaneRenderer(paneId, Buffer.concat([header, packed]));
        }
    }

    _getPacker(paneId) {
        const clientId = paneId ? `${this.id}:${paneId}` : this.id;
        // In lotus.js scope, we have access to clientPackers map via closure if we move it up,
        // or we can attach it to the exports/global.
        // Actually, let's just use the globalApp instance's closure if we can,
        // but here it's cleaner to just maintain them in a global map in this module.
        if (!globalPackers.has(clientId)) {
            globalPackers.set(clientId, new msgpackr.Packr({ useRecords: false }));
        }
        return globalPackers.get(clientId);
    }

    /**
     * Splits a large payload into chunks and sends them interleaved with the event loop.
     * Prevents the "Large Message DoS" by yielding back to the loop between chunks.
     */
    _chunkAndSend(packed, sendFn) {
        const CHUNK_SIZE = 128 * 1024; // 128KB chunks
        const total = Math.ceil(packed.length / CHUNK_SIZE);
        const msgId = (Math.random() * 0xFFFFFFFF) >>> 0;
        
        let index = 0;
        const sendNext = () => {
            if (index >= total) return;
            
            const start = index * CHUNK_SIZE;
            const end = Math.min(start + CHUNK_SIZE, packed.length);
            const chunkPayload = packed.subarray(start, end);
            
            const header = Buffer.allocUnsafe(9);
            header[0] = MSG_TYPE_CHUNK;
            header.writeUInt32BE(msgId, 1);
            header.writeUInt16BE(total, 5);
            header.writeUInt16BE(index, 7);
            
            const final = Buffer.concat([header, chunkPayload]);
            sendFn(final);
            
            index++;
            if (index < total) {
                // Strictly use setImmediate in Node.js to ensure we yield back to 
                // the main event loop (handling I/O and other messages).
                setImmediate(sendNext);
            }
        };
        
        sendNext();
    }

    sendToRenderer(channel, data, immediate = false) {
        const mainPane = this.panes.get('main');
        if (mainPane && mainPane.isRemote) {
            const jsonMsg = JSON.stringify({
                type: 'event',
                eventName: channel,
                payload: data,
            });
            this.handle.sendToRenderer(Buffer.from(jsonMsg));
            return;
        }

        // If this window has remote Track-2 sub-panes, route per-pane so Track-1 panes
        // receive MessagePack and Track-2 panes receive JSON envelopes (preventing raw
        // binary MessagePack broadcasts from hitting Track-2 JSON WebSocket listeners).
        let hasRemoteSubPane = false;
        for (const p of this.panes.values()) {
            if (p.isRemote && p.id !== 'main') {
                hasRemoteSubPane = true;
                break;
            }
        }
        if (hasRemoteSubPane) {
            for (const p of this.panes.values()) {
                if (!p.id.startsWith('__lotus_')) {
                    this.sendToPaneRenderer(p.id, channel, data, immediate);
                }
            }
            return;
        }

        if (!msgpackr) {
            console.error('[Lotus] msgpackr not loaded, cannot sendToRenderer');
            return;
        }
        
        this._batchQueue.push([channel, data]);
        const dataSize = (typeof data === 'string' ? data.length * 2 : (data?.byteLength ?? data?.length ?? 0));
        this._batchBytes += dataSize;
        
        // Mirror the frontend batch limit (800) AND byte limit (1MB) to prevent accidental 
        // "Infinity Batches" from triggering the chunker when we could have just sent smaller clean packets.
        // Also bypass the batcher entirely for "Whales" (> 256KB) to prevent heap pressure.
        if (immediate || channel === 'resize' || channel === 'resized' || 
            this._batchQueue.length >= 800 || this._batchBytes >= 1024 * 1024 || dataSize > 256 * 1024) {
            this._flushBatches();
        } else if (!this._batchTimer) {
            this._batchTimer = setImmediate(() => this._flushBatches());
        }
    }

    sendToPaneRenderer(paneId, channel, data, immediate = false) {
        const pane = this.panes.get(paneId);
        if (pane && pane.isRemote) {
            const jsonMsg = JSON.stringify({
                type: 'event',
                eventName: channel,
                payload: data,
            });
            this.handle.sendToPaneRenderer(paneId, Buffer.from(jsonMsg));
            return;
        }

        if (!msgpackr) {
            console.error('[Lotus] msgpackr not loaded, cannot sendToPaneRenderer');
            return;
        }
        
        if (!this._paneBatchQueues.has(paneId)) {
            this._paneBatchQueues.set(paneId, []);
            this._paneBatchBytes.set(paneId, 0);
        }
        const queue = this._paneBatchQueues.get(paneId);
        queue.push([channel, data]);
        
        const dataSize = (typeof data === 'string' ? data.length * 2 : (data?.byteLength ?? data?.length ?? 0));
        const currentBytes = this._paneBatchBytes.get(paneId) + dataSize;
        this._paneBatchBytes.set(paneId, currentBytes);
        
        if (immediate || channel === 'resize' || channel === 'resized' || 
            queue.length >= 800 || currentBytes >= 1024 * 1024 || dataSize > 256 * 1024) {
            this._flushBatches();
        } else if (!this._batchTimer) {
            this._batchTimer = setImmediate(() => this._flushBatches());
        }
    }

    /** Backward compatibility: executeScript targets the 'main' pane */
    executeScript(script) {
        const main = this.panes.get('main');
        if (main) main.executeScript(script);
    }

    close() {
        for (const pane of this.panes.values()) {
            if (pane && pane.isRemote) {
                defaultSecureConstellation.releaseSecureEngine(pane.surfaceId);
            }
        }
        this.handle.close();
    }

    setTitle(title) {
        this.handle.setTitle(title);
    }

    setSize(width, height) {
        this.handle.resize(width, height);
    }

    setMinSize(width, height) {
        this.handle.setMinSize(width, height);
    }

    setMaxSize(width, height) {
        this.handle.setMaxSize(width, height);
    }

    setPosition(x, y) {
        this.handle.setPosition(x, y);
    }

    updateDragRegions(rects) {
        if (!this.handle) return;
        
        // Handle both object-with-paneId and legacy array-only formats
        const paneId = rects.paneId;
        const rectsJson = JSON.stringify(rects);
        
        if (paneId && this.handle.updatePaneDragRegions) {
            this.handle.updatePaneDragRegions(paneId, rectsJson);
        } else if (this.handle.updateDragRegions) {
            this.handle.updateDragRegions(rectsJson);
        }
    }

    show() {
        this.handle.show();
    }

    hide() {
        this.handle.hide();
    }

    minimize() {
        if (this.handle && this.handle.minimize) {
            this.handle.minimize();
        }
    }

    unminimize() {
        if (this.handle && this.handle.unminimize) {
            this.handle.unminimize();
        }
    }

    maximize() {
        this.maximized = true;
        if (this.handle && this.handle.maximize) {
            this.handle.maximize();
        }
    }

    unmaximize() {
        this.maximized = false;
        if (this.handle && this.handle.unmaximize) {
            this.handle.unmaximize();
        }
    }

    isMaximized() {
        return Boolean(this.maximized);
    }

    toggleMaximize() {
        if (this.isMaximized()) {
            this.unmaximize();
        } else {
            this.maximize();
        }
        return this.maximized;
    }

    focus() {
        if (this.handle && this.handle.focus) {
            this.handle.focus();
        }
    }
}


    return ServoWindow;
};
