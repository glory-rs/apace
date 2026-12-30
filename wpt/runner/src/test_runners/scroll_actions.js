// Translate a single wheel step or one-finger pan into native input. Keep
// unsupported sources on the vendor fallback, never synthesize DOM offsets.
(() => {
    const driver = window.test_driver_internal;
    const unsupported = driver.action_sequence;
    driver.action_sequence = async function(sources, context) {
        const inputs = sources.filter(s => s.type !== "none");
        if (inputs.length !== 1 || (context && context !== window))
            return unsupported.call(this, sources, context);
        const input = inputs[0];
        const actions = input.actions.filter(a => a.type !== "pause");
        const send = (kind, x, y, dx, dy) => new Promise(resolve => {
            __apace_send_message(JSON.stringify({type:"scroll_input", kind, x, y, dx, dy}));
            // The host consumes messages between timer turns.
            setTimeout(resolve, 0);
        });
        if (input.type === "wheel" && actions.length === 1 && actions[0].type === "scroll") {
            const {origin, x, y, deltaX, deltaY} = actions[0];
            let left = 0, top = 0;
            if (origin && origin !== "viewport") {
                const box = origin.getBoundingClientRect();
                left = (Math.max(0, box.left) + Math.min(innerWidth, box.right)) / 2;
                top = (Math.max(0, box.top) + Math.min(innerHeight, box.bottom)) / 2;
            }
            return send("wheel", left + x, top + y, deltaX, deltaY);
        }
        if (input.type === "pointer" && input.parameters?.pointerType === "touch"
            && actions.map(a => a.type).join() === "pointerMove,pointerDown,pointerMove,pointerUp"
            && actions[0].origin === "viewport" && actions[2].origin === "viewport") {
            const [from, , to] = actions;
            return send("touch", from.x, from.y, from.x - to.x, from.y - to.y);
        }
        return unsupported.call(this, sources, context);
    };
})();
