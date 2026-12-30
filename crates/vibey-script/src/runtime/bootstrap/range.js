// DOM boundary points use UTF-16 offsets in CharacterData and child indices
// everywhere else. Keep those coordinates even when layout collapses whitespace.
(function () {
    "use strict";
    const ranges = new WeakMap();
    // Index by boundary container so edits to an unrelated subtree do not
    // scan every live range. The selection is the only strong owner here.
    const watchers = new WeakMap();
    const refs = new WeakMap();
    let hasRanges = false;

    function track(range, start, end) {
        hasRanges = true;
        let ref = refs.get(range);
        if (ref) {
            for (const [node] of bounds(range)) watchers.get(node).delete(ref);
        } else {
            ref = new WeakRef(range);
            refs.set(range, ref);
        }
        ranges.set(range, [start, end]);
        for (const [node] of [start, end]) {
            if (!watchers.has(node)) watchers.set(node, new Set());
            watchers.get(node).add(ref);
        }
    }
    const nodeType = Object.getOwnPropertyDescriptor(nodeProto, "nodeType").get;

    function fail(name) {
        throw new DOMException(name, name);
    }

    function checkNode(node) {
        if (!(node instanceof Node)) throw new TypeError("Expected a Node");
        if (!attributeData.has(node)) nodeType.call(node);
        return node;
    }

    function length(node) {
        return isData(node) ? node.data.length : node.childNodes.length;
    }

    function isData(node) {
        return [3, 4, 7, 8].includes(node.nodeType);
    }

    function point(node, offset) {
        checkNode(node);
        offset >>>= 0;
        if (node.nodeType === 10) fail("InvalidNodeTypeError");
        if (offset > length(node)) fail("IndexSizeError");
        return [node, offset];
    }

    function before(node) {
        const parent = checkNode(node).parentNode;
        if (!parent) fail("InvalidNodeTypeError");
        return [parent, parent.childNodes.indexOf(node)];
    }

    function after(node) {
        const [parent, index] = before(node);
        return [parent, index + 1];
    }

    function path(node) {
        const nodes = [];
        for (; node; node = node.parentNode) nodes.push(node);
        return nodes.reverse();
    }

    // Compare in tree order. An ancestor boundary immediately before a
    // child precedes every boundary in the child's subtree.
    function compare([a, x], [b, y]) {
        if (a === b) return Math.sign(x - y);
        const left = path(a), right = path(b);
        if (left[0] !== right[0]) return null;
        let i = 1;
        while (left[i] === right[i]) i++;
        const children = left[i - 1].childNodes;
        if (a === left[i - 1]) return x <= children.indexOf(right[i]) ? -1 : 1;
        if (b === right[i - 1]) return y <= children.indexOf(left[i]) ? 1 : -1;
        return children.indexOf(left[i]) < children.indexOf(right[i]) ? -1 : 1;
    }

    const rootOrder = new WeakMap();
    let nextRoot = 0;
    nodeProto.getRootNode = function getRootNode() { return path(checkNode(this))[0]; };
    nodeProto.compareDocumentPosition = function compareDocumentPosition(other) {
        checkNode(this);
        checkNode(other);
        if (this === other) return 0;
        const order = compare([this, 0], [other, 0]);
        if (order === null) {
            const a = this.getRootNode(), b = other.getRootNode();
            if (!rootOrder.has(a)) rootOrder.set(a, nextRoot++);
            if (!rootOrder.has(b)) rootOrder.set(b, nextRoot++);
            return Node.DOCUMENT_POSITION_DISCONNECTED | Node.DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC |
                (rootOrder.get(a) < rootOrder.get(b) ? Node.DOCUMENT_POSITION_FOLLOWING : Node.DOCUMENT_POSITION_PRECEDING);
        }
        return order < 0
            ? Node.DOCUMENT_POSITION_FOLLOWING | (this.contains(other) ? Node.DOCUMENT_POSITION_CONTAINED_BY : 0)
            : Node.DOCUMENT_POSITION_PRECEDING | (other.contains(this) ? Node.DOCUMENT_POSITION_CONTAINS : 0);
    };

    function bounds(range) {
        const value = ranges.get(range);
        if (!value) throw new TypeError("Expected an AbstractRange");
        return value;
    }

    function requireRange(range) {
        if (!(range instanceof Range)) throw new TypeError("Expected a Range");
        return bounds(range);
    }

    function update(range, start, end) {
        requireRange(range);
        track(range, start, end);
        if (range === selected && current()) paint();
    }

    function move(range, side, p) {
        const [start, end] = requireRange(range);
        if (side === 0) update(range, p, compare(p, end) === -1 ? end : p);
        else update(range, compare(p, start) === 1 ? start : p, p);
    }

    function position(range, node, offset, outside) {
        const [start, end] = requireRange(range);
        if (path(checkNode(node))[0] !== path(start[0])[0]) {
            if (outside) return null;
            fail("WrongDocumentError");
        }
        const p = point(node, offset);
        return compare(p, start) < 0 ? -1 : compare(p, end) > 0 ? 1 : 0;
    }

    class AbstractRange {
        constructor() {
            if (new.target === AbstractRange) throw new TypeError("Illegal constructor");
        }
        get startContainer() { return bounds(this)[0][0]; }
        get startOffset() { return bounds(this)[0][1]; }
        get endContainer() { return bounds(this)[1][0]; }
        get endOffset() { return bounds(this)[1][1]; }
        get collapsed() {
            const [a, b] = bounds(this);
            return a[0] === b[0] && a[1] === b[1];
        }
    }

    class StaticRange extends AbstractRange {
        constructor(init) {
            super();
            const {startContainer: a, startOffset: x, endContainer: b, endOffset: y} = init;
            if (x === undefined || y === undefined) throw new TypeError("Missing offset");
            for (const node of [a, b]) {
                if ([2, 10].includes(checkNode(node).nodeType)) fail("InvalidNodeTypeError");
            }
            ranges.set(this, [[a, x >>> 0], [b, y >>> 0]]);
        }
    }

    class Range extends AbstractRange {
        constructor() {
            super();
            track(this, [document, 0], [document, 0]);
        }
        get commonAncestorContainer() {
            let node = this.startContainer;
            while (!node.contains(this.endContainer)) node = node.parentNode;
            return node;
        }
        setStart(node, offset) {
            if (arguments.length < 2) throw new TypeError("Missing offset");
            move(this, 0, point(node, offset));
        }
        setEnd(node, offset) {
            if (arguments.length < 2) throw new TypeError("Missing offset");
            move(this, 1, point(node, offset));
        }
        setStartBefore(node) { move(this, 0, before(node)); }
        setStartAfter(node) { move(this, 0, after(node)); }
        setEndBefore(node) { move(this, 1, before(node)); }
        setEndAfter(node) { move(this, 1, after(node)); }
        collapse(toStart = false) {
            const p = requireRange(this)[toStart ? 0 : 1];
            update(this, p, p);
        }
        selectNode(node) {
            const [parent, i] = before(node);
            update(this, [parent, i], [parent, i + 1]);
        }
        selectNodeContents(node) {
            update(this, point(node, 0), [node, length(node)]);
        }
        cloneContents() { return contents(this, "clone"); }
        extractContents() { return contents(this, "extract"); }
        deleteContents() { contents(this, "delete"); }
        insertNode(node) {
            checkNode(node);
            const [start, offset] = requireRange(this)[0];
            const text = start.nodeType === 3 || start.nodeType === 4;
            const parent = text ? start.parentNode : start;
            const count = node.nodeType === 11 ? length(node) : 1;
            if (!parent || parent.nodeType === 2 || node.nodeType === 2 || isData(parent) || start === node || node.contains(parent) ||
                node.nodeType === 9 || (node.nodeType === 10 && parent.nodeType !== 9)) {
                fail("HierarchyRequestError");
            }
            if (parent.nodeType === 9) {
                const children = parent.childNodes.filter(n => n !== node);
                children.splice(offset, 0, ...(node.nodeType === 11 ? node.childNodes : [node]));
                const types = children.map(n => n.nodeType);
                if (types.includes(3) || types.includes(4) ||
                    types.indexOf(1) !== types.lastIndexOf(1) ||
                    types.indexOf(10) !== types.lastIndexOf(10) ||
                    (types.includes(1) && types.indexOf(1) < types.indexOf(10))) fail("HierarchyRequestError");
            }
            const collapsed = this.collapsed;
            let ref = text ? start.splitText(offset) : start.childNodes[offset] || null;
            if (ref === node) ref = node.nextSibling;
            if (node.parentNode) node.remove();
            const index = ref ? before(ref)[1] : length(parent);
            parent.insertBefore(node, ref);
            if (collapsed) this.setEnd(parent, index + count);
        }
        surroundContents(parent) {
            checkNode(parent);
            const common = this.commonAncestorContainer;
            for (const [boundary] of requireRange(this)) {
                for (let n = boundary; n !== common; n = n.parentNode) {
                    if (n.nodeType !== 3 && n.nodeType !== 4) fail("InvalidStateError");
                }
            }
            if ([9, 10, 11].includes(parent.nodeType)) fail("InvalidNodeTypeError");
            const fragment = this.extractContents();
            while (parent.firstChild) parent.removeChild(parent.firstChild);
            this.insertNode(parent);
            if (isData(parent)) fail("HierarchyRequestError");
            parent.appendChild(fragment);
            this.selectNode(parent);
        }
        cloneRange() {
            const copy = new Range();
            track(copy, ...requireRange(this));
            return copy;
        }
        detach() { requireRange(this); }
        compareBoundaryPoints(how, other) {
            const a = requireRange(this), b = requireRange(other);
            how &= 0xffff;
            if (how > 3) fail("NotSupportedError");
            const order = compare(a[how === 1 || how === 2 ? 1 : 0], b[how >= 2 ? 1 : 0]);
            if (order === null) fail("WrongDocumentError");
            return order;
        }
        comparePoint(node, offset) {
            if (arguments.length < 2) throw new TypeError("Missing offset");
            return position(this, node, offset, false);
        }
        isPointInRange(node, offset) {
            if (arguments.length < 2) throw new TypeError("Missing offset");
            return position(this, node, offset, true) === 0;
        }
        intersectsNode(node) {
            const [start, end] = requireRange(this);
            if (!checkNode(node).parentNode) return node.contains(start[0]);
            return compare(before(node), end) < 0 && compare(after(node), start) > 0;
        }
        toString() {
            const [start, end] = requireRange(this);
            let result = "";
            const visit = node => {
                if (node.nodeType === 3 || node.nodeType === 4) {
                    result += node.data.slice(node === start[0] ? start[1] : 0,
                                              node === end[0] ? end[1] : undefined);
                } else {
                    for (const child of node.childNodes) if (this.intersectsNode(child)) visit(child);
                }
            };
            if (!this.collapsed) visit(this.commonAncestorContainer);
            return result;
        }
    }

    for (const target of [Range, Range.prototype]) {
        for (const [name, value] of Object.entries({
            START_TO_START: 0, START_TO_END: 1, END_TO_END: 2, END_TO_START: 3,
        })) Object.defineProperty(target, name, {value, enumerable: true});
    }
    documentProto.createRange = function createRange() {
        const range = new Range();
        range.setStart(this, 0);
        return range;
    };
    Object.assign(globalThis, {AbstractRange, StaticRange, Range});

    // Decide which subtrees to move before editing any of them. Otherwise
    // removing an earlier sibling would invalidate the remaining child indices.
    function contents(range, mode) {
        const [start, end] = requireRange(range);
        const common = range.commonAncestorContainer;
        const doc = common.ownerDocument || common;
        const fragment = mode === "delete" ? undefined : doc.createDocumentFragment();
        if (range.collapsed) return fragment;
        let collapse = start;
        if (start[0] !== common) {
            let node = start[0];
            while (node.parentNode !== common) node = node.parentNode;
            collapse = after(node);
        }
        const actions = [];
        function collect(node, parent) {
            if (isData(node)) {
                const from = node === start[0] ? start[1] : 0;
                const to = node === end[0] ? end[1] : node.length;
                if (parent) {
                    const copy = node.cloneNode();
                    copy.data = node.data.slice(from, to);
                    actions.push(() => parent.appendChild(copy));
                }
                if (mode !== "clone") actions.push(() => node.deleteData(from, to - from));
                return;
            }
            for (const child of node.childNodes) {
                if (!range.intersectsNode(child)) continue;
                if (child.contains(start[0]) || child.contains(end[0])) {
                    if (!parent || isData(child)) {
                        collect(child, parent);
                    } else {
                        const copy = child.cloneNode();
                        actions.push(() => parent.appendChild(copy));
                        collect(child, copy);
                    }
                } else if (!parent) {
                    actions.push(() => child.remove());
                } else {
                    if (child.nodeType === 10) fail("HierarchyRequestError");
                    actions.push(() => parent.appendChild(mode === "clone" ? child.cloneNode(true) : child));
                }
            }
        }
        collect(common, fragment);
        for (const action of actions) action();
        if (mode !== "clone") update(range, collapse, collapse);
        return fragment;
    }

    // Collect affected ranges before mutating the DOM and publish both
    // endpoints together afterwards, once layout can see the final tree.
    function edit(nodes, change, transform) {
        const affected = new Set();
        for (const node of nodes) {
            const set = watchers.get(node);
            if (!set) continue;
            for (const ref of set) {
                const range = ref.deref();
                if (range) affected.add(range);
                else set.delete(ref);
            }
        }
        const active = affected.has(selected) && current();
        const result = change();
        for (const range of affected) {
            const [a, b] = bounds(range);
            track(range, transform(a), transform(b));
        }
        if (active) paint();
        return result;
    }

    const dataProto = Object.getPrototypeOf(document.createTextNode(""));
    const data = Object.getOwnPropertyDescriptor(dataProto, "data");
    const insert = nodeProto.insertBefore;
    Object.defineProperty(dataProto, "length", {
        configurable: true, get() { return this.data.length; },
    });
    dataProto.replaceData = function replaceData(offset, count, value) {
        if (arguments.length < 3) throw new TypeError("Missing replacement");
        offset = point(this, offset)[1];
        count = Math.min(count >>> 0, this.length - offset);
        value = String(value);
        const text = this.data.slice(0, offset) + value + this.data.slice(offset + count);
        edit([this], () => data.set.call(this, text), p => {
            if (p[0] !== this || p[1] <= offset) return p;
            return [this, p[1] <= offset + count ? offset : p[1] + value.length - count];
        });
    };
    dataProto.deleteData = function deleteData(offset, count) { this.replaceData(offset, count, ""); };
    dataProto.insertData = function insertData(offset, value) { this.replaceData(offset, 0, value); };
    dataProto.appendData = function appendData(value) { this.replaceData(this.length, 0, value); };
    dataProto.substringData = function substringData(offset, count) {
        offset = point(this, offset)[1];
        return this.data.slice(offset, offset + (count >>> 0));
    };
    dataProto.splitText = function splitText(offset) {
        if (!arguments.length || ![3, 4].includes(this.nodeType)) throw new TypeError("Expected Text and offset");
        offset = point(this, offset)[1];
        const tail = this.ownerDocument.createTextNode(this.data.slice(offset));
        const parent = this.parentNode;
        const index = parent ? after(this)[1] : 0;
        return edit([this, parent], () => {
            if (parent) insert.call(parent, tail, this.nextSibling);
            data.set.call(this, this.data.slice(0, offset));
            return tail;
        }, p => {
            if (p[0] === this && p[1] > offset) {
                return parent ? [tail, p[1] - offset] : [this, offset];
            }
            if (p[0] === parent && p[1] >= index) return [parent, p[1] + 1];
            return p;
        });
    };

    function subtree(root, nodes) {
        const stack = [root];
        while (stack.length) {
            const node = stack.pop();
            nodes.push(node);
            for (const child of node.childNodes) stack.push(child);
        }
    }

    for (const [proto, name] of [[dataProto, "data"], [nodeProto, "nodeValue"],
                                [nodeProto, "textContent"], [globalThis.Element?.prototype, "innerHTML"]]) {
        if (!proto) continue;
        const desc = Object.getOwnPropertyDescriptor(proto, name);
        if (!desc?.set) continue;
        Object.defineProperty(proto, name, {...desc, set(value) {
            if (!hasRanges) return desc.set.call(this, value);
            if (isData(this)) {
                this.replaceData(0, this.length, value ?? "");
            } else if (name === "nodeValue" || !this.firstChild) {
                desc.set.call(this, value);
            } else {
                const nodes = [];
                subtree(this, nodes);
                edit(nodes, () => desc.set.call(this, value), p => nodes.includes(p[0]) ? [this, 0] : p);
            }
        }});
    }

    // A removal relocates boundaries in the removed subtree to its old
    // position. Insertion shifts only parent offsets strictly after the gap.
    for (const method of ["appendChild", "insertBefore", "replaceChild", "removeChild", "remove"]) {
        const original = nodeProto[method];
        nodeProto[method] = function (child, ref) {
            const parent = method === "remove" ? this.parentNode : this;
            const old = method === "remove" ? this : method === "removeChild" ? child :
                        method === "replaceChild" ? ref : null;
            const add = method === "remove" || method === "removeChild" ? null : child;
            if (!parent) return original.apply(this, arguments);
            // Reject cycles before traversing or detaching any affected subtrees.
            if (add && (checkNode(add).contains(parent) || add.nodeType === 9 ||
                        (add.nodeType === 10 && parent.nodeType !== 9) || isData(parent))) {
                fail("HierarchyRequestError");
            }
            if (old && old.parentNode !== parent) fail("NotFoundError");
            if (method === "insertBefore" && ref && ref.parentNode !== parent) fail("NotFoundError");
            if (!hasRanges) return original.apply(this, arguments);
            const incoming = !add ? [] : add.nodeType === 11 ? add.childNodes : [add];
            if (method === "appendChild" && !incoming.some(n => n.parentNode)) {
                return original.apply(this, arguments);
            }
            const nodes = [parent], removed = [];
            for (const node of new Set([...incoming, old])) {
                if (!node?.parentNode) continue;
                // Fragment children leave from the front. For replaceChild,
                // moving an earlier sibling shifts the old child's index.
                const owner = node.parentNode;
                let index = owner === add ? 0 : before(node)[1];
                if (node === old && removed[0]?.owner === owner && removed[0].index < index) {
                    index--;
                }
                nodes.push(owner);
                subtree(node, nodes);
                removed.push({node, owner, index});
            }
            return edit(nodes, () => original.apply(this, arguments), p => {
                for (const {node, owner, index} of removed) {
                    if (node.contains(p[0])) p = [owner, index];
                    else if (p[0] === owner && p[1] > index) p = [owner, p[1] - 1];
                }
                if (incoming.length && p[0] === parent && p[1] > before(incoming[0])[1]) {
                    return [parent, p[1] + incoming.length];
                }
                return p;
            });
        };
    }

    const adopt = documentProto.adoptNode;
    documentProto.adoptNode = function (node) {
        if (!(this instanceof Document)) throw new TypeError("Expected a Document");
        if (checkNode(node).nodeType === 9) fail("NotSupportedError");
        const attr = attributeData.get(node);
        if (attr) {
            attr.owner?.removeAttributeNode(node);
            attr.doc = this;
            return node;
        }
        if (node.parentNode) node.parentNode.removeChild(node);
        return adopt.call(this, node);
    };

    // Route the variadic ParentNode and ChildNode operations through the
    // same removal and insertion steps once a live range has been created.
    function insertMany(parent, items, ref) {
        for (const item of items) {
            const node = item instanceof Node ? item : document.createTextNode(String(item));
            parent.insertBefore(node, ref);
        }
    }
    for (const proto of [documentProto, globalThis.Element?.prototype]) {
        if (!proto) continue;
        for (const method of ["append", "prepend", "replaceChildren"]) {
            const original = proto[method];
            proto[method] = function (...items) {
                if (!hasRanges) return original.apply(this, items);
                if (items.some(n => n instanceof Node && n.contains(this))) fail("HierarchyRequestError");
                if (method === "replaceChildren") {
                    for (const child of this.childNodes) child.remove();
                }
                let ref = method === "prepend" ? this.firstChild : null;
                while (ref && items.includes(ref)) ref = ref.nextSibling;
                insertMany(this, items, ref);
            };
        }
    }
    for (const method of ["before", "after", "replaceWith"]) {
        const original = nodeProto[method];
        nodeProto[method] = function (...items) {
            if (!hasRanges) return original.apply(this, items);
            const parent = this.parentNode;
            if (!parent) return;
            if (items.some(n => n instanceof Node && n.contains(parent))) fail("HierarchyRequestError");
            let ref = method === "before" ? this : this.nextSibling;
            while (ref && items.includes(ref)) ref = ref.nextSibling;
            if (method === "replaceWith") this.remove();
            insertMany(parent, items, ref);
        };
    }

    // A Selection holds the Range itself. Its direction is separate from
    // the ordered endpoints, including when the script moves a boundary.
    const selection = getSelection();
    const render = selection.setBaseAndExtent.bind(selection);
    const clear = selection.removeAllRanges.bind(selection);
    const ownsSelection = selection.hasScriptRange.bind(selection);
    const stringify = selection.toString;
    for (const name of ["setBaseAndExtent", "removeAllRanges", "empty", "hasScriptRange", "toString"]) {
        delete selection[name];
    }
    let selected = null, backwards = false;

    function current() {
        if (selected && !ownsSelection()) selected = null;
        return selected;
    }

    function endpoint(focus) {
        return current() ? bounds(selected)[focus !== backwards ? 1 : 0] : [null, 0];
    }

    function paint() {
        const [start, end] = bounds(selected);
        if (!document.contains(start[0]) || !document.contains(end[0])) {
            selection.removeAllRanges();
            return;
        }
        if (backwards) render(...end, ...start);
        else render(...start, ...end);
    }

    function replace(anchor, focus) {
        if (!document.contains(anchor[0]) || !document.contains(focus[0])) return;
        backwards = compare(anchor, focus) > 0;
        selected = new Range();
        track(selected, ...(backwards ? [focus, anchor] : [anchor, focus]));
        paint();
    }

    class Selection {
        constructor() { throw new TypeError("Illegal constructor"); }
        get rangeCount() { return current() ? 1 : 0; }
        get anchorNode() { return endpoint(false)[0]; }
        get anchorOffset() { return endpoint(false)[1]; }
        get focusNode() { return endpoint(true)[0]; }
        get focusOffset() { return endpoint(true)[1]; }
        get isCollapsed() { return !current() || selected.collapsed; }
        get type() { return !current() ? "None" : selected.collapsed ? "Caret" : "Range"; }
        get direction() { return this.isCollapsed ? "none" : backwards ? "backward" : "forward"; }
        getRangeAt(index) {
            if (!arguments.length) throw new TypeError("Missing index");
            if ((index >>> 0) !== 0 || !current()) fail("IndexSizeError");
            return selected;
        }
        addRange(range) {
            const [a, b] = requireRange(range);
            if (current() || !document.contains(a[0]) || !document.contains(b[0])) return;
            selected = range;
            backwards = false;
            paint();
        }
        removeRange(range) {
            requireRange(range);
            if (current() !== range) fail("NotFoundError");
            this.removeAllRanges();
        }
        removeAllRanges() {
            selected = null;
            clear();
        }
        empty() { this.removeAllRanges(); }
        setBaseAndExtent(anchor, anchorOffset, focus, focusOffset) {
            if (arguments.length < 4) throw new TypeError("Missing selection endpoint");
            replace(point(anchor, anchorOffset), point(focus, focusOffset));
        }
        collapse(node, offset = 0) {
            if (!arguments.length) throw new TypeError("Missing node");
            if (node == null) return this.removeAllRanges();
            const p = point(node, offset);
            replace(p, p);
        }
        setPosition(node, offset = 0) { this.collapse(...arguments); }
        collapseToStart() {
            if (!current()) fail("InvalidStateError");
            const [start] = bounds(selected);
            replace(start, start);
        }
        collapseToEnd() {
            if (!current()) fail("InvalidStateError");
            const [, end] = bounds(selected);
            replace(end, end);
        }
        extend(node, offset = 0) {
            if (!document.contains(checkNode(node))) return;
            if (!current()) fail("InvalidStateError");
            replace(endpoint(false), point(node, offset));
        }
        selectAllChildren(node) {
            replace(point(node, 0), [node, node.childNodes.length]);
        }
        containsNode(node, partial = false) {
            if (!document.contains(checkNode(node)) || !current()) return false;
            const [start, end] = bounds(selected);
            return partial
                ? compare(start, [node, length(node)]) < 0 && compare(end, [node, 0]) > 0
                : compare(start, [node, 0]) <= 0 && compare(end, [node, length(node)]) >= 0;
        }
        deleteFromDocument() {
            if (current()) selected.deleteContents();
        }
        toString() { return stringify.call(this); }
    }
    Object.setPrototypeOf(selection, Selection.prototype);
    globalThis.Selection = Selection;
})();
