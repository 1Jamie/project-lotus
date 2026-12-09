//! LayoutBuilder, LayoutScope, and Anchor constants for @lotus-gui/core.

const Anchor = {
    None: 0,
    Fill: 1,
    Left: 2,
    Right: 3,
    Top: 4,
    Bottom: 5
};

const _napiWarnedOnce = new Set();

function _callNapiOptional(handle, method, ...args) {
    const fn = handle && handle[method];
    if (typeof fn === 'function') {
        fn.apply(handle, args);
        return true;
    }
    if (!_napiWarnedOnce.has(method)) {
        _napiWarnedOnce.add(method);
        console.warn(`[Lotus] Native ${method} is not available yet; layout mutation was a no-op.`);
    }
    return false;
}

function _resolveLayoutCallbackArgs(optsOrFn, maybeFn) {
    if (typeof optsOrFn === 'function') {
        return { containerOpts: {}, fn: optsOrFn };
    }
    if (typeof optsOrFn === 'object' && optsOrFn !== null) {
        return {
            containerOpts: optsOrFn,
            fn: typeof maybeFn === 'function' ? maybeFn : () => {},
        };
    }
    return { containerOpts: {}, fn: typeof maybeFn === 'function' ? maybeFn : () => {} };
}

function _splitChildFieldsFromOpts(opts, direction) {
    const o = opts || {};
    let size;
    if (o.size !== undefined) {
        size = { kind: 'fixed', value: Number(o.size) };
    } else if (o.weight !== undefined) {
        size = { kind: 'weight', value: Number(o.weight) };
    } else if (direction === 'horizontal' && o.width !== undefined) {
        size = { kind: 'fixed', value: Number(o.width) };
    } else if (direction === 'vertical' && o.height !== undefined) {
        size = { kind: 'fixed', value: Number(o.height) };
    } else {
        size = { kind: 'weight', value: 1 };
    }
    return {
        size,
        min: o.min !== undefined ? Number(o.min) : 1,
        max: o.max !== undefined ? Number(o.max) : null,
        resizable: Boolean(o.resizable),
        visible: o.visible !== false,
        detached: Boolean(o.detached),
    };
}

function _paneOptsFromSizingOpts(opts) {
    if (!opts || typeof opts !== 'object') return {};
    const {
        size, weight, min, max, resizable, detached, width, height,
        ...rest
    } = opts;
    return rest;
}

class LayoutScope {
    constructor(builder, direction, splitId, containerOpts) {
        this._builder = builder;
        this._direction = direction;
        this._splitId = splitId;
        this._containerOpts = containerOpts || {};
        this._children = [];
    }

    pane(id, sizeOrOpts, maybeOpts) {
        let sizingOpts;
        if (typeof sizeOrOpts === 'number') {
            sizingOpts = { size: sizeOrOpts, ...(maybeOpts || {}) };
        } else if (typeof sizeOrOpts === 'object' && sizeOrOpts !== null) {
            sizingOpts = { ...(maybeOpts || {}), ...sizeOrOpts };
        } else {
            sizingOpts = maybeOpts || {};
        }
        const child = _splitChildFieldsFromOpts(sizingOpts, this._direction);
        this._builder._registerTreeLeaf(id, _paneOptsFromSizingOpts(sizingOpts));
        this._children.push({
            ...child,
            node: { type: 'leaf', paneId: id },
        });
        return this;
    }

    row(id, optsOrFn, maybeFn) {
        return this._nestedContainer('horizontal', id, optsOrFn, maybeFn);
    }

    col(id, optsOrFn, maybeFn) {
        return this._nestedContainer('vertical', id, optsOrFn, maybeFn);
    }

    split(id, opts, fn) {
        const direction = opts && opts.direction === 'vertical' ? 'vertical' : 'horizontal';
        const callback = typeof fn === 'function' ? fn : () => {};
        const inner = new LayoutScope(this._builder, direction, id, opts || {});
        callback(inner);
        const splitNode = {
            type: 'split',
            id,
            direction,
            children: inner._children,
        };
        const child = _splitChildFieldsFromOpts(opts || {}, this._direction);
        this._children.push({ ...child, node: splitNode });
        return this;
    }

    _nestedContainer(direction, id, optsOrFn, maybeFn) {
        const { containerOpts, fn } = _resolveLayoutCallbackArgs(optsOrFn, maybeFn);
        const inner = new LayoutScope(this._builder, direction, id, containerOpts);
        fn(inner);
        const splitNode = {
            type: 'split',
            id,
            direction,
            children: inner._children,
        };
        const child = _splitChildFieldsFromOpts(containerOpts, this._direction);
        this._children.push({ ...child, node: splitNode });
        return this;
    }
}

class LayoutBuilder {
    constructor() {
        this._panes = [];
        this._currentDockOrder = 0;
        this._fillTree = null;
        this._fillUsesSplit = false;
    }

    _registerTreeLeaf(id, options = {}) {
        this._panes.push({
            ...options,
            id,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            anchor: Anchor.None,
            visible: options.visible !== false,
            zIndex: options.zIndex || 0,
        });
    }

    _setRootSplit(direction, id, optsOrFn, maybeFn) {
        const { containerOpts, fn } = _resolveLayoutCallbackArgs(optsOrFn, maybeFn);
        if (this._fillTree && this._fillUsesSplit) {
            console.warn('[Lotus] LayoutBuilder: replacing previous Fill-slot split');
        }
        const scope = new LayoutScope(this, direction, id, containerOpts);
        fn(scope);
        this._fillTree = {
            type: 'split',
            id,
            direction,
            children: scope._children,
        };
        this._fillUsesSplit = true;
        return this;
    }

    row(id, optsOrFn, maybeFn) {
        return this._setRootSplit('horizontal', id, optsOrFn, maybeFn);
    }

    col(id, optsOrFn, maybeFn) {
        return this._setRootSplit('vertical', id, optsOrFn, maybeFn);
    }

    split(id, opts, fn) {
        const direction = opts && opts.direction === 'vertical' ? 'vertical' : 'horizontal';
        const callback = typeof fn === 'function' ? fn : () => {};
        if (this._fillTree && this._fillUsesSplit) {
            console.warn('[Lotus] LayoutBuilder: replacing previous Fill-slot split');
        }
        const scope = new LayoutScope(this, direction, id, opts || {});
        callback(scope);
        this._fillTree = {
            type: 'split',
            id,
            direction,
            children: scope._children,
        };
        this._fillUsesSplit = true;
        return this;
    }

    _buildLayoutTree() {
        const dockChildren = [];
        const docked = this._panes
            .filter(p => p.anchor !== undefined && p.anchor !== Anchor.None)
            .slice()
            .sort((a, b) => (a.dockOrder || 0) - (b.dockOrder || 0));

        let fillDocked = false;
        for (const p of docked) {
            if (p.anchor === Anchor.Fill) {
                fillDocked = true;
                if (this._fillUsesSplit && this._fillTree) {
                    dockChildren.push({
                        anchor: Anchor.Fill,
                        node: this._fillTree,
                        size: { kind: 'weight', value: 1 },
                        min: p.min !== undefined ? Number(p.min) : 1,
                        max: p.max !== undefined ? Number(p.max) : null,
                        resizable: Boolean(p.resizable),
                        visible: p.visible !== false,
                        detached: false,
                    });
                    continue;
                }
            }

            let fixedVal = 0;
            if (p.anchor === Anchor.Left || p.anchor === Anchor.Right) {
                fixedVal = Math.max(1, Number(p.width) || 0);
            } else if (p.anchor === Anchor.Top || p.anchor === Anchor.Bottom) {
                fixedVal = Math.max(1, Number(p.height) || 0);
            }

            const node = p.anchor === Anchor.Fill
                ? { type: 'leaf', paneId: p.id }
                : { type: 'leaf', paneId: p.id };

            dockChildren.push({
                anchor: p.anchor,
                node,
                size: p.anchor === Anchor.Fill
                    ? { kind: 'weight', value: 1 }
                    : { kind: 'fixed', value: fixedVal },
                min: p.min !== undefined ? Number(p.min) : 1,
                max: p.max !== undefined ? Number(p.max) : null,
                resizable: Boolean(p.resizable),
                visible: p.visible !== false,
                detached: false,
            });
        }

        if (this._fillUsesSplit && this._fillTree && !fillDocked) {
            dockChildren.push({
                anchor: Anchor.Fill,
                node: this._fillTree,
                size: { kind: 'weight', value: 1 },
                min: 1,
                max: null,
                resizable: false,
                visible: true,
                detached: false,
            });
        }

        return { type: 'dockRoot', children: dockChildren };
    }

    left(id, width, options = {}) {
        this._panes.push({
            ...options,
            id,
            width,
            x: 0, y: 0, height: 0, // Placeholder
            anchor: Anchor.Left,
            dockOrder: this._currentDockOrder++
        });
        return this;
    }

    right(id, width, options = {}) {
        this._panes.push({
            ...options,
            id,
            width,
            x: 0, y: 0, height: 0, // Placeholder
            anchor: Anchor.Right,
            dockOrder: this._currentDockOrder++
        });
        return this;
    }

    top(id, height, options = {}) {
        this._panes.push({
            ...options,
            id,
            height,
            x: 0, y: 0, width: 0, // Placeholder
            anchor: Anchor.Top,
            dockOrder: this._currentDockOrder++
        });
        return this;
    }

    bottom(id, height, options = {}) {
        this._panes.push({
            ...options,
            id,
            height,
            x: 0, y: 0, width: 0, // Placeholder
            anchor: Anchor.Bottom,
            dockOrder: this._currentDockOrder++
        });
        return this;
    }

    fill(id, options = {}) {
        this._panes.push({
            ...options,
            id,
            x: 0, y: 0, width: 0, height: 0, // Placeholder
            anchor: Anchor.Fill,
            dockOrder: this._currentDockOrder++
        });
        return this;
    }

    absolute(id, x, y, width, height, options = {}) {
        this._panes.push({
            ...options,
            id,
            x,
            y,
            width,
            height,
            anchor: Anchor.None,
            dockOrder: this._currentDockOrder++
        });
        return this;
    }

    config() {
        return {
            panes: this._panes,
            layout: this._buildLayoutTree(),
        };
    }
}


module.exports = { Anchor, LayoutScope, LayoutBuilder };
