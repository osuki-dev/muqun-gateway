// Event-driven dirty signal for macOS WKWebView snapshots (0% CPU when idle).
(() => {
    const origRAF = window.requestAnimationFrame.bind(window);
    let queued = false;
    let activeAnims = 0;

    const post = kind => {
        try {
            window.webkit.messageHandlers.muqunDirty.postMessage(kind);
        } catch {}
    };

    function hasRunningAnimations() {
        if (typeof document.getAnimations === "function") {
            const running = document
                .getAnimations()
                .filter(a => a.playState === "running").length;
            activeAnims = running;
            return running > 0;
        }
        return activeAnims > 0;
    }

    function flush() {
        queued = false;
        const animating = hasRunningAnimations();
        post(animating ? "anim" : "dirty");
        if (animating) {
            queued = true;
            origRAF(flush);
        }
    }

    function mark() {
        if (!queued) {
            queued = true;
            origRAF(flush);
        }
    }

    window.requestAnimationFrame = cb => {
        mark();
        return origRAF(cb);
    };

    if (typeof Element !== "undefined" && typeof Element.prototype.animate === "function") {
        const origAnimate = Element.prototype.animate;
        Element.prototype.animate = function (...args) {
            activeAnims++;
            mark();
            return origAnimate.apply(this, args);
        };
    }

    const observeRoot = () => {
        const root = document.documentElement || document;
        if (!root) return;
        new MutationObserver(mark).observe(root, {
            subtree: true,
            childList: true,
            attributes: true,
            characterData: true,
        });
    };
    if (document.documentElement) {
        observeRoot();
    } else {
        addEventListener("DOMContentLoaded", observeRoot, { once: true });
    }

    for (const ev of ["scroll", "input", "change", "focus", "blur", "resize", "load"]) {
        addEventListener(ev, mark, { capture: true, passive: true });
    }
    for (const ev of ["animationstart", "transitionrun"]) {
        addEventListener(
            ev,
            () => {
                activeAnims++;
                mark();
            },
            { capture: true, passive: true },
        );
    }
    for (const ev of ["animationend", "animationcancel", "transitionend", "transitioncancel"]) {
        addEventListener(
            ev,
            () => {
                activeAnims = Math.max(0, activeAnims - 1);
                mark();
            },
            { capture: true, passive: true },
        );
    }
    mark();
})();
