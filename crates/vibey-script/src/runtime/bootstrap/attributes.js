// Attribute nodes are separate tree roots, even when attached to an
// element. They have no children and never enter the layout tree.
const attributeData = new WeakMap();
(function () {
    const byElement = new WeakMap();
    const Attr = makeInterface("Attr", Object.create(nodeProto));
    globalThis.Attr = Attr;

    function createAttr(doc, name, owner, value) {
        const node = Object.create(Attr.prototype);
        attributeData.set(node, {doc, name, owner, value});
        return node;
    }

    Object.defineProperties(Attr.prototype, {
        nodeType: {value: Node.ATTRIBUTE_NODE},
        nodeName: {get() { return this.name; }},
        name: {get() { return attributeData.get(this).name; }},
        localName: {get() { return this.name; }},
        specified: {value: true},
        ownerElement: {get() { return attributeData.get(this).owner; }},
        ownerDocument: {get() { return this.ownerElement?.ownerDocument || attributeData.get(this).doc; }},
        parentNode: {value: null},
        parentElement: {value: null},
        firstChild: {value: null},
        lastChild: {value: null},
        previousSibling: {value: null},
        nextSibling: {value: null},
        childNodes: {get() { return []; }},
        isConnected: {value: false},
        contains: {value(other) { return other === this; }},
        hasChildNodes: {value() { return false; }},
        cloneNode: {value() { return createAttr(this.ownerDocument, this.name, null, this.value); }},
    });
    for (const key of ["value", "nodeValue", "textContent"]) {
        Object.defineProperty(Attr.prototype, key, {
            get() {
                const {name, owner, value} = attributeData.get(this);
                return owner?.getAttribute(name) ?? value;
            },
            set(input) {
                const data = attributeData.get(this);
                data.value = String(key !== "value" && input == null ? "" : input);
                data.owner?.setAttribute(data.name, data.value);
            },
        });
    }
    documentProto.createAttribute = function createAttribute(name) {
        return createAttr(this, String(name).toLowerCase(), null, "");
    };
    if (!globalThis.Element) return;
    const proto = Element.prototype;
    proto.getAttributeNode = function getAttributeNode(name) {
        name = String(name).toLowerCase();
        const value = this.getAttribute(name);
        if (value === null) return null;
        if (!byElement.has(this)) byElement.set(this, new Map());
        const nodes = byElement.get(this);
        if (!nodes.has(name)) nodes.set(name, createAttr(this.ownerDocument, name, this, value));
        return nodes.get(name);
    };
    const remove = proto.removeAttribute;
    proto.removeAttribute = function removeAttribute(name) {
        name = String(name).toLowerCase();
        const nodes = byElement.get(this);
        const attr = nodes?.get(name);
        if (attr) {
            const data = attributeData.get(attr);
            data.value = attr.value;
            data.doc = this.ownerDocument;
            data.owner = null;
            nodes.delete(name);
        }
        remove.call(this, name);
    };
    Object.defineProperty(proto, "attributes", {
        configurable: true,
        get() {
            const nodes = this.getAttributeNames().map(name => this.getAttributeNode(name));
            Object.defineProperties(nodes, {
                item: {value(index) { return this[index >>> 0] ?? null; }},
                getNamedItem: {value: name => this.getAttributeNode(name)},
            });
            return nodes;
        },
    });
})();
