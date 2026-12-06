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

    function flush() {
        queued = false;
        post(activeAnims > 0 ? "anim" : "dirty");
        if (activeAnims > 0) {
            if (typeof document.getAnimations === "function") {
                activeAnims = document.getAnimations().filter(
                    a => a.playState === "running",
                ).length;
            }
            if (activeAnims > 0) {
                queued = true;
                origRAF(flush);
            }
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
