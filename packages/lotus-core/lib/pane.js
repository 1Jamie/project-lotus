//! Pane wrapper class for @lotus-gui/core.

const EventEmitter = require('events');
const crypto = require('node:crypto');
const { Anchor } = require('./layout.js');

module.exports = function createPaneClass({ hostIpcRouter }) {
class Pane extends EventEmitter {
    constructor(window, id, visible = true) {
        super();
        this.window = window;
        this.id = id;
        this.surfaceId = `${window.id}:${id}`;
        this.visible = Boolean(visible);
        this._pendingNavId = null;
        this._pendingUrl = null;
        this.isRemote = false;
        this.isIsolated = false;
        this._engineInstance = null;
        this._shm = null;
        this._url = 'about:blank';
        this._layout = {
            anchor: Anchor.None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            zIndex: 0,
            dockOrder: 0,
        };
        this._crashed = null;
        this.autoRespawn = false;
        this.autoRespawnMaxAttempts = 3;
        this._autoRespawnFailures = 0;
        this._autoRespawnHealthyTimer = null;
    }

    loadUrl(url) {
        this._url = url;
        const navId = `nav-${crypto.randomBytes(8).toString('hex')}`;
        this._pendingNavId = navId;
        this._pendingUrl = url;
        hostIpcRouter.surfaceTracker.startNavigation(this.surfaceId, navId, url);
        if (this.isRemote && this._engineInstance) {
            try {
                this._engineInstance.controlStream.write(JSON.stringify({
                    type: 'Navigate',
                    surface_id: this.surfaceId,
                    navigation_id: 1,
                    url,
                }) + '\n');
            } catch {}
        } else {
            this.window.handle.loadUrlInPane(this.id, url);
        }
    }

    sendInput(event) {
        if (this.isRemote && this._engineInstance) {
            try {
                this._engineInstance.controlStream.write(JSON.stringify({
                    type: 'Input',
                    event,
                }) + '\n');
            } catch {}
        }
    }

    executeScript(script) {
        this.window.handle.executeScriptInPane(this.id, script);
    }

    setRect(x, y, width, height) {
        if (this._layout) {
            this._layout.x = x;
            this._layout.y = y;
            this._layout.width = width;
            this._layout.height = height;
            // Rust SetPaneRect permanently undocks the pane; keep JS in sync.
            this._layout.anchor = Anchor.None;
        }
        this.window.handle.setPaneRect(this.id, x, y, width, height);
    }

    /**
     * Move the dock quad. `durationMs: 0` (default) snaps via setRect and configures
     * Servo / nested clients. A non-zero duration tweens visually (texture scales into
     * the animating quad) and configures once at the destination.
     * @param {number} x
     * @param {number} y
     * @param {number} width
     * @param {number} height
     * @param {{ durationMs?: number }} [opts]
     * @returns {Promise<void>}
     */
    movePane(x, y, width, height, opts = {}) {
        const durationMs = Math.max(0, Number(opts.durationMs) || 0);
        const tx = Number(x) || 0;
        const ty = Number(y) || 0;
        const tw = Math.max(1, Number(width) || 1);
        const th = Math.max(1, Number(height) || 1);

        if (durationMs <= 0) {
            this.setRect(tx, ty, tw, th);
            return Promise.resolve();
        }

        if (this._movePaneTimer) {
            clearTimeout(this._movePaneTimer);
            this._movePaneTimer = null;
        }

        const from = {
            x: this._layout?.x ?? tx,
            y: this._layout?.y ?? ty,
            width: this._layout?.width ?? tw,
            height: this._layout?.height ?? th,
        };
        const start = Date.now();
        const handle = this.window && this.window.handle;
        const hasVisual =
            handle && typeof handle.setPaneRectVisual === 'function';

        return new Promise((resolve) => {
            const tick = () => {
                const t = Math.min(1, (Date.now() - start) / durationMs);
                // Ease-out quad.
                const e = 1 - (1 - t) * (1 - t);
                const cx = from.x + (tx - from.x) * e;
                const cy = from.y + (ty - from.y) * e;
                const cw = from.width + (tw - from.width) * e;
                const ch = from.height + (th - from.height) * e;
                if (this._layout) {
                    this._layout.x = cx;
                    this._layout.y = cy;
                    this._layout.width = cw;
                    this._layout.height = ch;
                    this._layout.anchor = Anchor.None;
                }
                if (t >= 1) {
                    this._movePaneTimer = null;
                    this.setRect(tx, ty, tw, th);
                    resolve();
                    return;
                }
                if (hasVisual) {
                    handle.setPaneRectVisual(this.id, cx, cy, cw, ch);
                } else {
                    this.setRect(cx, cy, cw, ch);
                }
                this._movePaneTimer = setTimeout(tick, 16);
            };
            tick();
        });
    }

    /**
     * Fixed client resolution for decoupled external panes (`clientSizing: { width, height }`).
     * No-op when the pane follows the dock.
     */
    setClientSize(width, height) {
        if (!this.isExternal || this._externalFollowsDock) {
            return;
        }
        const w = Math.max(32, Math.floor(Number(width) || 0));
        const h = Math.max(32, Math.floor(Number(height) || 0));
        if (!w || !h) return;
        if (this.window?.handle?.setExternalClientSize) {
            this.window.handle.setExternalClientSize(this.id, w, h);
        }
        this._externalClientSize = { width: w, height: h };
    }

    get zIndex() {
        return this._layout ? this._layout.zIndex : 0;
    }

    set zIndex(val) {
        const z = Number(val) || 0;
        if (this._layout) {
            this._layout.zIndex = z;
        }
        if (this.window && this.window.handle && typeof this.window.handle.setPaneZIndex === 'function') {
            this.window.handle.setPaneZIndex(this.id, z);
        }
    }

    /**
     * Update dock thickness without clearing the pane's anchor.
     * Left/Right use width; Top/Bottom use height; Fill/None are no-ops.
     * Accepts a single scalar for the consumed axis: pane.setSize(240).
     */
    setSize(width, height) {
        const anchor = this._layout ? this._layout.anchor : Anchor.None;
        if (anchor === Anchor.Fill || anchor === Anchor.None) {
            return;
        }

        const w = Number(width);
        const h = height === undefined ? w : Number(height);
        const safeW = Number.isFinite(w) ? w : 0;
        const safeH = Number.isFinite(h) ? h : 0;

        if (this._layout) {
            if (anchor === Anchor.Left || anchor === Anchor.Right) {
                this._layout.width = Math.max(1, safeW);
            } else if (anchor === Anchor.Top || anchor === Anchor.Bottom) {
                this._layout.height = Math.max(1, safeH);
            }
        }

        const apply = () => {
            if (typeof this.window.handle.setPaneSize === 'function') {
                this.window.handle.setPaneSize(this.id, safeW, safeH);
            }
        };
        if (this.window._layoutBatchDepth > 0) {
            this.window._queueLayoutMutation(apply);
        } else {
            apply();
        }
    }

    setWeight(weight) {
        const w = Number(weight);
        const safeW = Number.isFinite(w) ? Math.max(0, w) : 0;
        const apply = () => _callNapiOptional(this.window.handle, 'setPaneWeight', this.id, safeW);
        if (this.window._layoutBatchDepth > 0) {
            this.window._queueLayoutMutation(apply);
        } else {
            apply();
        }
    }

    remove() {
        this.window.removePane(this.id);
    }

    setVisible(visible) {
        const want = Boolean(visible);
        this.visible = want;
        // Crash / respawn cover mode: remote stays compositor-visible (vsync) under chrome.
        if (this.isRemote && (this._crashed || this._respawning)) {
            const crash = this.window.panes.get(crashChromePaneId(this.id));
            if (want && crash) {
                coverRemoteWithCrashChrome(this.window, this, crash);
            } else {
                this.window.handle.setPaneVisible(this.id, false);
                if (crash) {
                    crash.visible = false;
                    crash.window.handle.setPaneVisible(crash.id, false);
                }
            }
            return;
        }
        this.window.handle.setPaneVisible(this.id, this.visible);
    }

    setKeepAliveWhenHidden(enabled) {
        this.keepAliveWhenHidden = !!enabled;
        _callNapiOptional(this.window.handle, 'setPaneKeepAliveWhenHidden', this.id, this.keepAliveWhenHidden);
    }

    setGameModeTouch(enabled) {
        this.gameModeTouch = !!enabled;
        _callNapiOptional(this.window.handle, 'setPaneGameModeTouch', this.id, this.gameModeTouch);
    }

    sendActivityHeartbeat(x = 8, y = 8) {
        _callNapiOptional(this.window.handle, 'sendPaneActivityHeartbeat', this.id, Number(x) || 0, Number(y) || 0);
    }

    /** Skip hit-testing so clicks fall through (atrium crosshair / game-mode overlay-only). */
    setPassthrough(passthrough) {
        this.pointerPassthrough = !!passthrough;
        if (this.window?.handle && typeof this.window.handle.setPanePassthrough === 'function') {
            this.window.handle.setPanePassthrough(this.id, this.pointerPassthrough);
        }
    }

    /** Configure GPU Dual-Kawase backdrop blur behind this pane's translucent regions. */
    setBackdropBlur(options) {
        this.backdropBlur = options || null;
        if (this.window?.handle && typeof this.window.handle.setPaneBackdropBlur === 'function') {
            this.window.handle.setPaneBackdropBlur(this.id, this.backdropBlur);
        }
    }

    isVisible() {
        return this.visible;
    }

    toggleVisible() {
        this.setVisible(!this.visible);
        return this.visible;
    }

    focus() {
        this.window.handle.focusPane(this.id);
    }

    updateDragRegions(rects) {
        this.window.handle.updatePaneDragRegions(this.id, JSON.stringify(rects));
    }
}


    return Pane;
};
