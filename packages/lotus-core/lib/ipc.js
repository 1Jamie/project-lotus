//! IpcMain and MessageAssembler for @lotus-gui/core.

const EventEmitter = require('events');
const crypto = require('node:crypto');

module.exports = function createIpcLayer({ windows, hostIpcRouter, hostIpcPolicy, msgpackr, dispatchToSurface, normalizeOrigin }) {
class IpcMain extends EventEmitter {
    constructor() {
        super();
    }

    /** Broadcast a message to ALL open windows. */
    send(channel, data) {
        for (const win of windows.values()) {
            win.sendToRenderer(channel, data);
        }
    }

    /**
     * Send a message to a single window by its ID.
     * Used internally by handle() to route invoke() replies to the
     * originating window only, avoiding unnecessary broadcasts.
     */
    sendTo(clientId, channel, data) {
        if (!clientId) return;
        
        // Handle both windowId and windowId:paneId formats
        const [windowId, paneId] = clientId.split(':');
        const win = windows.get(windowId);
        if (!win) return;
        
        if (paneId) {
            win.sendToPaneRenderer(paneId, channel, data);
        } else {
            win.sendToRenderer(channel, data);
        }
    }

    /**
     * Register a request/reply handler for window.lotus.invoke() calls.
     * The handler receives the payload (with _replyId stripped) and may
     * return a value or a Promise. The resolved value is automatically
     * sent back to the originating renderer window only (not broadcast).
     * Thrown / rejected errors are forwarded as { _error: message }.
     */
    handle(channel, handler) {
        // EventEmitter passes extra args -- second arg is the windowId (or windowId:paneId) 
        // threaded through ipcMain.emit() by the batch routing code below.
        this.on(channel, async (data, fromClientId) => {
            const replyId = data && data._replyId;
            if (!replyId) return; // not an invoke() call; ignore
            const payload = Object.assign({}, data);
            delete payload._replyId;

            // Security Boundary: Sandboxed surfaces (Track 2) cannot invoke privileged Track 1 host handlers!
            if (fromClientId) {
                let surface = hostIpcRouter.surfaceTracker.getSurface(fromClientId);
                if (!surface && !fromClientId.includes(':')) {
                    surface = hostIpcRouter.surfaceTracker.getSurface(`${fromClientId}:main`);
                }
                if (surface && surface.secure) {
                    const errMessage = `E_UNAUTHORIZED: Sandboxed surface "${fromClientId}" cannot invoke privileged host handler "${channel}"`;
                    const replyEnvelope = {
                        type: 'reply',
                        id: replyId,
                        error: errMessage
                    };
                    const jsonBuf = Buffer.from(JSON.stringify(replyEnvelope));
                    if (typeof dispatchToSurface === 'function') {
                        try {
                            dispatchToSurface(surface.surfaceId, jsonBuf);
                        } catch (_) {}
                    }
                    this.emit('security-violation', {
                        surfaceId: fromClientId,
                        method: channel,
                        error: errMessage,
                        payload
                    });
                    this.sendTo(fromClientId, replyId, { _error: errMessage });
                    return;
                }
            }

            try {
                const result = await handler(payload);
                // Reply to the originating client (window or pane) if possible.
                if (fromClientId) {
                    this.sendTo(fromClientId, replyId, result);
                } else {
                    this.send(replyId, result); // fallback for legacy paths
                }
            } catch (err) {
                const errPayload = { _error: err?.message ?? String(err) };
                if (fromClientId) {
                    this.sendTo(fromClientId, replyId, errPayload);
                } else {
                    this.send(replyId, errPayload);
                }
            }
        });
    }

    register(method, handler, options) {
        const unregisterFromRouter = hostIpcRouter.registerSecureMethod(method, handler, options);

        const onMethodCall = async (data, fromClientId) => {
            const replyId = data && data._replyId;
            if (!replyId) return;

            const payload = Object.assign({}, data);
            delete payload._replyId;

            try {
                const targetClientId = fromClientId || 'main-window:main';
                let surface = hostIpcRouter.surfaceTracker.getSurface(targetClientId);
                if (!surface && !targetClientId.includes(':')) {
                    surface = hostIpcRouter.surfaceTracker.getSurface(`${targetClientId}:main`);
                }
                if (!surface) {
                    const err = new Error(`E_SURFACE_NOT_FOUND: Surface "${targetClientId}" is not registered`);
                    err.code = 'E_SURFACE_NOT_FOUND';
                    throw err;
                }

                // Execute Track 2 inbound validation
                const envelope = {
                    method,
                    documentId: surface.activeDocumentId,
                    payload
                };
                const wireBytes = JSON.stringify(payload).length;
                const regEntry = hostIpcRouter.validateTrack2Inbound(surface, envelope, wireBytes);
                const reqDocId = surface.activeDocumentId;
                const reqGenId = regEntry.generationId;

                // Execute handler
                const rawResult = await regEntry.handler(payload);

                // Execute Track 2 post-await validation
                if (!hostIpcRouter.validateTrack2PostAwait(surface, regEntry, reqDocId, reqGenId)) {
                    return; // Dropped post-await
                }

                // Two-phase output projection (supports both `returns` and `schema`)
                const outputSchema = options ? (options.returns || options.schema) : undefined;
                const safeResult = hostIpcPolicy.validateAndProjectOutput(outputSchema, rawResult);

                // Reply to originating client
                if (surface && surface.secure) {
                    const replyEnvelope = {
                        type: 'reply',
                        id: replyId,
                        result: safeResult
                    };
                    const jsonBuf = Buffer.from(JSON.stringify(replyEnvelope));
                    if (typeof dispatchToSurface === 'function') {
                        try {
                            dispatchToSurface(surface.surfaceId, jsonBuf);
                        } catch (_) {}
                    }
                    if (fromClientId) {
                        this.sendTo(fromClientId, replyId, safeResult);
                    }
                } else if (fromClientId) {
                    this.sendTo(fromClientId, replyId, safeResult);
                } else {
                    this.send(replyId, safeResult);
                }
            } catch (err) {
                const errMessage = err?.message ?? String(err);
                if (errMessage.includes('E_CHANNEL_FORBIDDEN') || errMessage.includes('E_SURFACE_SECURE_MISMATCH') || errMessage.includes('E_IPC_INELIGIBLE')) {
                    this.emit('security-violation', {
                        surfaceId: fromClientId || 'main-window:main',
                        method,
                        error: errMessage,
                        payload
                    });
                }
                const errPayload = { _error: errMessage };
                const targetClientId = fromClientId || 'main-window:main';
                let surface = hostIpcRouter.surfaceTracker.getSurface(targetClientId);
                if (!surface && !targetClientId.includes(':')) {
                    surface = hostIpcRouter.surfaceTracker.getSurface(`${targetClientId}:main`);
                }
                if (surface && surface.secure) {
                    const replyEnvelope = {
                        type: 'reply',
                        id: replyId,
                        error: err?.message ?? String(err)
                    };
                    const jsonBuf = Buffer.from(JSON.stringify(replyEnvelope));
                    if (typeof dispatchToSurface === 'function') {
                        try {
                            dispatchToSurface(surface.surfaceId, jsonBuf);
                        } catch (_) {}
                    }
                }
                if (fromClientId) {
                    this.sendTo(fromClientId, replyId, errPayload);
                } else {
                    this.send(replyId, errPayload);
                }
            }
        };

        this.on(method, onMethodCall);

        return () => {
            unregisterFromRouter();
            this.off(method, onMethodCall);
        };
    }

    registerEvent(eventName, options) {
        return hostIpcRouter.registerSecureEvent(eventName, options);
    }

    unregister(method) {
        this.removeAllListeners(method);
        return hostIpcRouter.unregisterSecureMethod(method);
    }
}

const isProfiling = process.argv.includes('--profile');

const MSG_TYPE_CONTROL = 0x01;
const MSG_TYPE_DATA = 0x02;
const MSG_TYPE_CHUNK = 0x03;

/**
 * Handles reassembly of multi-part (chunked) IPC messages.
 * Prevents main thread blocking during large transfers (e.g. 10MB+)
 * by allowing the event loop to interleave other tasks between chunks.
 */
class MessageAssembler {
    constructor(onComplete) {
        this.assemblies = new Map();
        this.onComplete = onComplete;
        this.CLEANUP_INTERVAL = 10000; // 10s
        
        const timer = setInterval(() => this.cleanup(), this.CLEANUP_INTERVAL);
        if (timer && typeof timer.unref === 'function') {
            timer.unref();
        }
    }

    handleChunk(clientId, data, unpacker) {
        if (data.length < 9) return;
        
        // Protocol: [Type(1)][MsgID(4)][Total(2)][Index(2)][Payload(N)]
        const msgId = data.readUInt32BE(1);
        const total = data.readUInt16BE(5);
        const index = data.readUInt16BE(7);
        const payload = data.subarray(9);
        
        const key = `${clientId}:${msgId}`;
        let assembly = this.assemblies.get(key);
        
        if (!assembly) {
            assembly = {
                chunks: new Array(total),
                received: 0,
                total: total,
                lastActivity: Date.now()
            };
            this.assemblies.set(key, assembly);
        }
        
        if (!assembly.chunks[index]) {
            assembly.chunks[index] = payload;
            assembly.received++;
            assembly.lastActivity = Date.now();
        }
        
        if (assembly.received === assembly.total) {
            this.assemblies.delete(key);
            const fullBuffer = Buffer.concat(assembly.chunks);
            this.onComplete(clientId, fullBuffer, unpacker);
        }
    }

    cleanup() {
        const now = Date.now();
        for (const [key, assembly] of this.assemblies) {
            if (now - assembly.lastActivity > this.CLEANUP_INTERVAL) {
                this.assemblies.delete(key);
            }
        }
    }
}
    return { IpcMain, MessageAssembler, MSG_TYPE_CONTROL, MSG_TYPE_DATA, MSG_TYPE_CHUNK };
};
