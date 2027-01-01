// Small helpers shared by the management pages. Every action still works
// without them: the buttons are hidden and the submit buttons stay visible.
(() => {
    const root = document.documentElement;
    root.classList.add("js");

    for (const form of document.querySelectorAll("form[data-auto]"))
        form.addEventListener("change", e => {
            // A date range is two fields and has its own button.
            if (!e.target.closest("[data-manual]")) form.requestSubmit();
        });

    // View switches are plain radio buttons. Only the last choice is kept.
    for (const choice of document.querySelectorAll("input[data-keep]")) {
        const slot = "view-" + choice.name;
        try { if (localStorage.getItem(slot) === choice.id) choice.checked = true; } catch {}
        choice.addEventListener("change", () => { try { localStorage.setItem(slot, choice.id); } catch {} });
    }

    for (const button of document.querySelectorAll("button[data-copy]")) {
        button.addEventListener("click", async () => {
            const text = button.dataset.copy;
            const old = button.title;
            try {
                await navigator.clipboard.writeText(text);
                button.classList.add("copied");
                button.title = "已复制";
            } catch {
                const source = button.parentElement.querySelector("code");
                if (source) getSelection().selectAllChildren(source);
                button.title = "无法写入剪贴板，已选中文字";
            }
            setTimeout(() => { button.classList.remove("copied"); button.title = old; }, 1800);
        });
    }

    const all = document.querySelector("input[data-all]");
    if (all) {
        const rows = [...document.querySelectorAll("input[data-pick]:not(:disabled)")];
        const count = document.querySelector("[data-count]");
        const sync = () => {
            const visible = rows.filter(r => !r.closest("[hidden]"));
            const n = visible.filter(r => r.checked).length;
            all.checked = n > 0 && n === visible.length;
            all.indeterminate = n > 0 && n < visible.length;
            all.disabled = !visible.length;
            if (count) count.textContent = rows.filter(r => r.checked).length;
        };
        all.addEventListener("change", () => {
            for (const r of rows) if (!r.closest("[hidden]")) r.checked = all.checked;
            sync();
        });
        for (const r of rows) r.addEventListener("change", sync);
        const find = document.querySelector("input[data-find]");
        find?.addEventListener("input", () => {
            const q = find.value.trim().toLowerCase();
            for (const r of rows) {
                const line = r.closest("label");
                line.hidden = !line.textContent.toLowerCase().includes(q);
            }
            sync();
        });
        sync();
    }

    // The content changes by itself. An image tells whether the service is
    // there, reloading while it restarts would leave the page.
    if (document.querySelector("[data-again]")) {
        const look = () => {
            const probe = new Image();
            probe.onload = () => location.reload();
            probe.onerror = () => setTimeout(look, 1500);
            probe.src = "/manage/ready.svg?" + Date.now();
        };
        setTimeout(look, 1500);
    }

    // The content changes by itself. An image tells whether the service is
    // there, reloading while it restarts would leave the page.
    if (document.querySelector("[data-again]")) {
        const look = () => {
            const probe = new Image();
            probe.onload = () => location.reload();
            probe.onerror = () => setTimeout(look, 1500);
            probe.src = "/manage/ready.svg?" + Date.now();
        };
        setTimeout(look, 1500);
    }

    // Close an open date panel on Escape or an outside click.
    const pops = document.querySelectorAll("details.date-pop");
    document.addEventListener("click", e => {
        for (const d of pops) if (d.open && !d.contains(e.target)) d.open = false;
    });
    document.addEventListener("keydown", e => {
        if (e.key === "Escape") for (const d of pops) d.open = false;
    });
})();
