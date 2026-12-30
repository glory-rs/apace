// Manual popovers do not run the auto/hint dismissal algorithms.
let closeChangedPopover;
(() => {
    if (!globalThis.HTMLElement) return;
    const proto = HTMLElement.prototype;
    const state = proto.popoverState;
    delete proto.popoverState;
    const changing = new WeakSet();
    const pending = new WeakMap();

    const send = proto.popoverEvent;
    delete proto.popoverEvent;

    function change(el, force) {
        if (el.namespaceURI !== "http://www.w3.org/1999/xhtml" || el.popover !== "manual") {
            throw new DOMException("Expected a manual popover", "NotSupportedError");
        }
        const wasOpen = state.call(el);
        const open = force === undefined ? !wasOpen : force;
        if (open === wasOpen) return wasOpen;
        if (!el.isConnected) {
            throw new DOMException("Invalid popover state", "InvalidStateError");
        }
        let canceled;
        if (changing.has(el)) return wasOpen;
        changing.add(el);
        try { canceled = send.call(el, true, wasOpen, open); } finally { changing.delete(el); }
        if (canceled) return state.call(el);
        if (!el.isConnected || (open && el.popover !== "manual") || state.call(el) !== wasOpen) {
            return state.call(el);
        }
        state.call(el, open);

        queueToggle(el, wasOpen, open);
        return open;
    }

    function queueToggle(el, wasOpen, open) {
        // An element may detach before its task runs. Only another
        // queued transition can change the event's destination state.
        const previous = pending.get(el);
        if (previous) {
            wasOpen = previous.wasOpen;
            clearTimeout(previous.timer);
        }
        const timer = setTimeout(() => {
            pending.delete(el);
            send.call(el, false, wasOpen, open);
        }, 0);
        pending.set(el, {wasOpen, timer});
    }

    // Mutating an open popover's mode hides it after the attribute
    // change, with the same event ordering as hidePopover().
    closeChangedPopover = el => {
        if (changing.has(el)) return;
        changing.add(el);
        try {
            send.call(el, true, true, false);
        } finally {
            changing.delete(el);
            if (state.call(el)) state.call(el, false);
            queueToggle(el, true, false);
        }
    };

    Object.defineProperties(proto, {
        popover: {
            configurable: true, enumerable: true,
            get() {
                const value = this.getAttribute("popover");
                if (value === null) return null;
                const mode = value.toLowerCase();
                return mode === "" || mode === "auto" ? "auto" : mode === "hint" ? "hint" : "manual";
            },
            set(value) {
                if (value === null) this.removeAttribute("popover");
                else this.setAttribute("popover", value);
            },
        },
        showPopover: { configurable: true, writable: true, value() { change(this, true); } },
        hidePopover: { configurable: true, writable: true, value() { change(this, false); } },
        togglePopover: { configurable: true, writable: true, value(options) {
            const force = options === null ? undefined :
                typeof options === "object" ? options.force : options;
            return change(this, force === undefined ? undefined : Boolean(force));
        } },
    });
})();
