// Attribute nodes are separate tree roots, even when attached to an
// element. They have no children and never enter the layout tree.
const attributeData = new WeakMap();
(function () {
    const byElement = new WeakMap();
    const Attr = makeInterface("Attr", Object.create(nodeProto));
    globalThis.Attr = Attr;

    function createAttr(doc, name, owner, value, ns = "", prefix = "") {
        const node = Object.create(Attr.prototype);
        attributeData.set(node, {doc, name, owner, value, ns, prefix});
        return node;
    }

    Object.defineProperties(Attr.prototype, {
        nodeType: {value: Node.ATTRIBUTE_NODE},
        nodeName: {get() { return this.name; }},
        name: {get() { return this.prefix ? this.prefix + ":" + this.localName : this.localName; }},
        localName: {get() { return attributeData.get(this).name; }},
        namespaceURI: {get() { return attributeData.get(this).ns || null; }},
        prefix: {get() { return attributeData.get(this).prefix || null; }},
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
        cloneNode: {value() {
            const {name, ns, prefix} = attributeData.get(this);
            return createAttr(this.ownerDocument, name, null, this.value, ns, prefix);
        }},
    });
    for (const key of ["value", "nodeValue", "textContent"]) {
        Object.defineProperty(Attr.prototype, key, {
            get() {
                const {name, owner, value, ns} = attributeData.get(this);
                return owner?.getAttributeNS(ns, name) ?? value;
            },
            set(input) {
                const data = attributeData.get(this);
                data.value = String(key !== "value" && input == null ? "" : input);
                if (data.owner) write.call(data.owner, data.ns, data.prefix || null, data.name, data.value);
            },
        });
    }
    documentProto.createAttribute = function createAttribute(name) {
        return createAttr(this, String(name).toLowerCase(), null, "");
    };
    if (!globalThis.Element) return;
    const proto = Element.prototype;
    const entries = proto.attributeEntries, writeNS = proto.writeAttributeNS;
    function write(ns, prefix, local, value) {
        if (writeNS.call(this, ns, prefix, local, value)) closeChangedPopover(this);
    }
    const set = proto.setAttribute;
    proto.setAttribute = function (name, value) {
        name = String(name);
        if (name.toLowerCase() !== "popover") return set.call(this, name, value);
        write.call(this, "", null, "popover", String(value));
    };
    delete proto.attributeEntries;
    delete proto.writeAttributeNS;

    // Keep identity across adoption and both qualified and namespace lookups.
    const key = (ns, name) => ns.length + ":" + ns + name;
    const qualified = ([, prefix, local]) => prefix ? prefix + ":" + local : local;
    function find(el, ns, name) {
        ns = ns == null ? "" : String(ns);
        name = String(name);
        return entries.call(el).find(([uri, , local]) => uri === ns && local === name);
    }
    function wrap(el, entry) {
        if (!entry) return null;
        const [ns, prefix, name, value] = entry;
        if (!byElement.has(el)) byElement.set(el, new Map());
        const nodes = byElement.get(el), id = key(ns, name);
        if (!nodes.has(id)) nodes.set(id, createAttr(el.ownerDocument, name, el, value, ns, prefix));
        return nodes.get(id);
    }
    proto.getAttributeNames = function () { return entries.call(this).map(qualified); };
    proto.getAttributeNode = function (name) {
        name = String(name);
        const attrs = entries.call(this);
        return wrap(this, attrs.find(e => qualified(e) === name) ||
            attrs.find(e => !e[0] && qualified(e) === name.toLowerCase()));
    };
    proto.getAttributeNodeNS = function (ns, name) { return wrap(this, find(this, ns, name)); };
    proto.getAttributeNS = function (ns, name) { return find(this, ns, name)?.[3] ?? null; };
    proto.setAttributeNS = function (ns, qualifiedName, value) {
        ns = ns == null ? "" : String(ns);
        qualifiedName = String(qualifiedName);
        const parts = qualifiedName.split(":");
        const local = parts.pop(), prefix = parts[0] ?? null;
        if (!local || prefix === "" || parts.length > 1 || /[\s/>=]/.test(qualifiedName)) {
            throw new DOMException("Invalid attribute name", "InvalidCharacterError");
        }
        if ((prefix && !ns) || (prefix === "xml" && ns !== "http://www.w3.org/XML/1998/namespace") ||
            ((prefix === "xmlns" || qualifiedName === "xmlns") !== (ns === "http://www.w3.org/2000/xmlns/"))) {
            throw new DOMException("Invalid attribute namespace", "NamespaceError");
        }
        value = String(value);
        const existing = find(this, ns, local);
        write.call(this, ns, existing ? existing[1] || null : prefix, local, value);
    };
    function detach(el, attr, value = attr.value) {
        const data = attributeData.get(attr);
        data.value = value;
        data.doc = el.ownerDocument;
        data.owner = null;
        byElement.get(el).delete(key(data.ns, data.name));
    }
    proto.setAttributeNode = proto.setAttributeNodeNS = function (attr) {
        const data = attributeData.get(attr);
        if (!data) throw new TypeError("Expected an Attr");
        if (data.owner && data.owner !== this) throw new DOMException("Attribute in use", "InUseAttributeError");
        const old = this.getAttributeNodeNS(data.ns, data.name);
        if (old === attr) return old;
        if (old) {
            detach(this, old);
            if (old.prefix !== attr.prefix) write.call(this, data.ns, old.prefix, data.name, null);
        }
        write.call(this, data.ns, attr.prefix, data.name, data.value);
        data.owner = this;
        if (!byElement.has(this)) byElement.set(this, new Map());
        byElement.get(this).set(key(data.ns, data.name), attr);
        return old;
    };
    function remove(el, attr) {
        if (!attr) return;
        detach(el, attr);
        write.call(el, attr.namespaceURI || "", attr.prefix, attr.localName, null);
    }
    proto.removeAttributeNode = function (attr) {
        const data = attributeData.get(attr);
        if (!data) throw new TypeError("Expected an Attr");
        if (data.owner !== this) throw new DOMException("Attribute not found", "NotFoundError");
        remove(this, attr);
        return attr;
    };
    proto.removeAttribute = function (name) { remove(this, this.getAttributeNode(name)); };
    proto.removeAttributeNS = function (ns, name) { remove(this, this.getAttributeNodeNS(ns, name)); };

    // Native boolean setters can remove attributes without calling removeAttribute.
    // Snapshot only cached wrappers. A stylesheet's disabled property can change
    // without removing an attribute, so verify the removal after the setter.
    for (const name of ["disabled", "hidden", "autofocus"]) {
        const desc = Object.getOwnPropertyDescriptor(proto, name);
        Object.defineProperty(proto, name, {...desc, set(value) {
            const attr = !value && byElement.get(this)?.get(key("", name));
            const previous = attr && attr.value;
            desc.set.call(this, value);
            if (attr && !find(this, "", name)) detach(this, attr, previous);
        }});
    }

    Object.defineProperty(proto, "attributes", {
        configurable: true,
        get() {
            const nodes = entries.call(this).map(entry => wrap(this, entry));
            Object.defineProperties(nodes, {
                item: {value(index) { return this[index >>> 0] ?? null; }},
                getNamedItem: {value: name => this.getAttributeNode(name)},
            });
            return nodes;
        },
    });
})();
