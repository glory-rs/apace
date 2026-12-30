    // Use the same keyframe parser, easing and interpolation as CSS animations.
    // Seeking a paused effect adjusts its delay on the document timeline.
    if (typeof Element !== "undefined") {
        let nextAnimation = 0;
        const keyframeRule = (frames) => {
            const scratch = document.createElement("div");
            const offsets = frames.map(f => f.offset == null ? null : Number(f.offset));
            if (offsets.length) {
                offsets[offsets.length - 1] ??= 1;
                offsets[0] ??= 0;
            }
            for (let i = 1, prev = 0; i < offsets.length; i++) {
                if (offsets[i] === null) continue;
                if (offsets[i] < offsets[prev]) throw new TypeError("Unsorted keyframe offsets");
                for (let j = prev + 1; j < i; j++) {
                    offsets[j] = offsets[prev] + (offsets[i] - offsets[prev]) * (j - prev) / (i - prev);
                }
                prev = i;
            }
            return frames.map((frame, i) => {
                const offset = offsets[i];
                if (!(0 <= offset && offset <= 1)) throw new TypeError("Invalid keyframe offset");
                scratch.removeAttribute("style");
                for (const [key, value] of Object.entries(frame)) {
                    if (key === "offset") continue;
                    const property = key === "cssOffset" ? "offset"
                        : key === "easing" ? "animation-timing-function"
                        : key === "composite" ? "animation-composition"
                        : key.startsWith("--") ? key : toKebab(key);
                    scratch.style.setProperty(property, String(value));
                }
                return offset * 100 + "%{" + (scratch.getAttribute("style") || "") + "}";
            }).join("");
        };
        Object.defineProperty(Element.prototype, "animate", {
            configurable: true, writable: true,
            value: function animate(keyframes, options = {}) {
                if (typeof options === "number") options = {duration: options};
                const duration = Number(options.duration || 0);
                if (!(duration >= 0)) throw new TypeError("Invalid animation duration");
                let frames = keyframes || [];
                if (!Array.isArray(frames)) {
                    const pairs = Object.entries(frames);
                    const count = Math.max(0, ...pairs.map(([, v]) => Array.isArray(v) ? v.length : 1));
                    frames = Array.from({length: count}, (_, i) => {
                        const frame = {};
                        for (const [k, v] of pairs) {
                            const item = Array.isArray(v) ? v[i] : i === count - 1 ? v : undefined;
                            if (item !== undefined) frame[k] = item;
                        }
                        return frame;
                    });
                }
                const name = "apaceEffect" + ++nextAnimation;
                const style = document.createElement("style");
                const rule = "@keyframes " + name + "{" + keyframeRule(frames) + "}";
                (document.head || document.documentElement).appendChild(style);
                style.sheet.insertRule(rule, 0);
                const target = this;
                const css = target.style;
                const delay = Number(options.delay || 0);
                const fields = {
                    animationName: name, animationDuration: duration + "ms",
                    animationDelay: delay + "ms", animationTimingFunction: options.easing || "linear",
                    animationPlayState: "running", animationFillMode: options.fill || "none",
                    animationDirection: options.direction || "normal",
                    animationIterationCount: options.iterations === Infinity ? "infinite" : String(options.iterations ?? 1),
                };
                const old = {};
                for (const [key, value] of Object.entries(fields)) {
                    old[key] = css[key];
                    css[key] = value;
                }
                let held = 0, start = Date.now(), state = "running";
                const restore = () => {
                    if (css.animationName === name) {
                        css.animationName = "none";
                        getComputedStyle(target).animationName;
                        for (const key of Object.keys(old)) {
                            if (old[key]) css[key] = old[key];
                            else css.removeProperty(toKebab(key));
                        }
                    }
                    style.remove();
                };
                const end = delay + duration * Number(options.iterations ?? 1);
                let complete, timer;
                const finished = new Promise(resolve => { complete = resolve; });
                const schedule = () => {
                    clearTimeout(timer);
                    if (state !== "running" || !Number.isFinite(end)) return;
                    timer = setTimeout(() => {
                        if (state !== "running") return;
                        state = "finished";
                        held = end;
                        if (["forwards", "both"].includes(options.fill)) {
                            css.animationDelay = (delay - end) + "ms";
                        } else {
                            restore();
                        }
                        complete(animation);
                    }, Math.max(0, end - held));
                };
                const animation = {
                    finished,
                    get playState() { return state; },
                    get currentTime() { return state === "running" ? Date.now() - start : held; },
                    set currentTime(ms) {
                        held = Number(ms);
                        start = Date.now() - held;
                        css.animationDelay = (delay - held) + "ms";
                        schedule();
                    },
                    pause() {
                        held = this.currentTime;
                        clearTimeout(timer);
                        state = "paused";
                        css.animationPlayState = state;
                    },
                    play() {
                        start = Date.now() - held;
                        state = "running";
                        schedule();
                        css.animationPlayState = state;
                    },
                    cancel() {
                        clearTimeout(timer);
                        restore();
                        state = "idle";
                        held = null;
                    },
                };
                schedule();
                return animation;
            },
        });
    }
