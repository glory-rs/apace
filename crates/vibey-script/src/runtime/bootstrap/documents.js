// Documents without a browsing context are separate tree roots. They share
// the runtime's node arena, but never participate in the window's selection.
(function () {
    const createRoot = documentProto.createDetachedDocument;
    const createType = documentProto.createDocumentType;
    delete documentProto.createDetachedDocument;
    delete documentProto.createDocumentType;

    function Document() {
        if (!new.target) throw new TypeError("Illegal constructor");
        const doc = createRoot.call(document);
        Object.defineProperties(doc, {
            defaultView: {value: null},
            getSelection: {value() { return null; }},
            documentElement: {get() { return this.childNodes.find(n => n.nodeType === 1) || null; }},
            head: {get() { return this.documentElement?.children.find(n => n.nodeName === "HEAD") || null; }},
            body: {get() { return this.documentElement?.children.find(n => n.nodeName === "BODY") || null; }},
            createCDATASection: {value(data) {
                const node = this.createTextNode(data);
                Object.defineProperties(node, {
                    nodeType: {value: 4},
                    nodeName: {value: "#cdata-section"},
                });
                return node;
            }},
        });
        return doc;
    }
    Document.prototype = documentProto;
    documentProto.constructor = Document;
    globalThis.Document = Document;

    const implementation = {
        createDocumentType(name, publicId, systemId) {
            return createType.call(document, name, publicId, systemId);
        },
        createDocument(namespace, name, doctype = null) {
            const doc = new Document();
            if (doctype) doc.appendChild(doctype);
            if (name) doc.appendChild(doc.createElementNS(namespace, name));
            return doc;
        },
        createHTMLDocument(title) {
            const doc = new Document();
            doc.appendChild(this.createDocumentType("html", "", ""));
            const html = doc.appendChild(doc.createElement("html"));
            const head = html.appendChild(doc.createElement("head"));
            if (title !== undefined) head.appendChild(doc.createElement("title")).textContent = title;
            html.appendChild(doc.createElement("body"));
            return doc;
        },
    };
    Object.defineProperties(documentProto, {
        implementation: {value: implementation, configurable: true},
        doctype: {get() { return this.childNodes.find(n => n.nodeType === 10) || null; }},
    });
})();
