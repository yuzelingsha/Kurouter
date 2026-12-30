// Only the API management page permits this exact script. Fetch one current
// value on a click, never prefill the page or keep a copy in browser storage.
(() => {
    let clear = () => {};
    window.addEventListener("pagehide", () => clear());
    document.addEventListener("visibilitychange", () => { if (document.hidden) clear(); });
    document.addEventListener("keydown", e => { if (e.key === "Escape") clear(); });

    for (const field of document.querySelectorAll("#clients .key-field")) {
        const text = field.querySelector("code");
        const mask = text.textContent;
        const toggle = field.querySelector(".key-toggle");
        const copy = field.querySelector(".key-copy");
        const label = copy.querySelector("span");
        const result = field.nextElementSibling;

        function conceal() {
            text.textContent = mask;
            text.setAttribute("aria-label", "密钥已隐藏");
            text.removeAttribute("tabindex");
            toggle.title = "显示密钥";
            toggle.setAttribute("aria-pressed", "false");
        }

        async function act(show) {
            const wasVisible = toggle.getAttribute("aria-pressed") === "true";
            clear();
            if (show && wasVisible) return;
            const controller = new AbortController();
            const signal = controller.signal;
            let timer;
            clear = () => {
                clearTimeout(timer);
                controller.abort();
                conceal();
                field.removeAttribute("aria-busy");
                copy.classList.remove("copied");
                label.textContent = "复制";
                result.textContent = "";
            };
            field.setAttribute("aria-busy", "true");
            let failure = "读取失败，请刷新后重试";
            async function read() {
                const response = await fetch("/manage/client/value", {
                    method: "POST", mode: "same-origin", credentials: "same-origin",
                    cache: "no-store", redirect: "error", signal,
                    headers: { "X-Kurouter-Key": "read" },
                    body: new URLSearchParams({ id: field.dataset.client })
                });
                if (response.status === 401) failure = "登录已过期，请重新登录";
                if (response.status === 409) failure = "密钥不可用，请检查来源或刷新";
                if (!response.ok || response.headers.get("Content-Type") !== "application/json")
                    throw new Error();
                const key = await response.json();
                if (signal.aborted || document.hidden || typeof key !== "string" || !key)
                    throw new Error();
                return key;
            }
            const manual = "无法写入剪贴板，请点眼睛后手动复制";
            try {
                if (show) {
                    text.textContent = await read();
                    text.removeAttribute("aria-label");
                    text.tabIndex = 0;
                    toggle.title = "隐藏密钥";
                    toggle.setAttribute("aria-pressed", "true");
                    timer = setTimeout(clear, 20000);
                } else {
                    // Safari requires write() during the user gesture, before the network round trip.
                    if (navigator.clipboard?.write && window.ClipboardItem) {
                        const data = read().then(key => new Blob([key], { type: "text/plain" }));
                        data.catch(() => {});
                        try {
                            await navigator.clipboard.write([new ClipboardItem({ "text/plain": data })]);
                        } catch (error) {
                            await data;
                            failure = manual;
                            throw error;
                        }
                    } else {
                        const key = await read();
                        failure = manual;
                        await navigator.clipboard.writeText(key);
                    }
                    if (signal.aborted) return;
                    copy.classList.add("copied");
                    label.textContent = "已复制";
                    timer = setTimeout(clear, 2200);
                }
            } catch {
                if (!signal.aborted) result.textContent = failure;
            } finally {
                if (!signal.aborted) field.removeAttribute("aria-busy");
            }
        }

        toggle.addEventListener("click", () => act(true));
        copy.addEventListener("click", () => act(false));
        field.closest("tr").querySelector(".edit-key").addEventListener("click", () => clear());
        toggle.disabled = copy.disabled = false;
    }
})();
