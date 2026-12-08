"use strict";
/* agentHUB 前端：左栏找会话，右栏读会话、导出交接文档。
   约定：所有操作都要有反馈 —— 按钮在进行中显示转圈并禁用，完成后短暂显示 ✓，结果用提示条说明。 */

const $ = (s) => document.querySelector(s);
const icon = (name, cls = "") => `<svg class="ic ${cls}" aria-hidden="true"><use href="#i-${name}"/></svg>`;
const TOOLNAMES = {
  claude: "CLAUDE",
  codex: "CODEX",
  dsh: "DSH",
  hermes: "HERMES",
  opencode: "OPENCODE",
  workbuddy: "WORKBUDDY",
};
const TOOLCOLOR = {
  claude: "var(--c-claude)",
  codex: "var(--c-codex)",
  dsh: "var(--c-dsh)",
  hermes: "var(--c-hermes)",
  opencode: "var(--c-opencode)",
  workbuddy: "var(--c-wb)",
};
const toolName = (t) => TOOLNAMES[t] || String(t || "").toUpperCase();
const state = {
  tool: "",
  q: "",
  cwd: null, // null = 不按目录过滤；"" = 未知目录
  group: "roots",
  offset: 0,
  view: "sessions",
  current: null,
  children: [], // 当前会话的直接子任务
  msgOffset: 0,
  msgTotal: 0,
  msgMode: "chat",
  msgOrder: "asc",
  listSeq: 0,
  msgSeq: 0,
  sel: new Map(), // 稳定消息 ID → 消息，跨视图 / 分页保留
  lastSel: null,
  sessSel: new Map(), // "tool/id" → 会话，跨过滤 / 搜索保留
  expanded: new Set(),
  positions: new Map(),
  query: "",
  matches: [],
  matchIndex: 0,
  total: null,
};
const keyOf = (s) => s.tool + "/" + s.session_id;
const sessPath = (s) => `${encodeURIComponent(s.tool)}/${encodeURIComponent(s.session_id)}`;
const fmtN = (n) => (n >= 10000 ? (n / 10000).toFixed(1) + " 万" : String(n));
const dirName = (cwd) => (cwd || "").split(/[\\/]/).filter(Boolean).pop() || "未知目录";

/* 时间显示：今天只显示时刻，今年显示月日，更早显示完整日期 */
function fmtWhen(iso) {
  if (!iso) return "";
  const now = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  const today = `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`;
  if (iso.slice(0, 10) === today) return iso.slice(11, 16);
  if (iso.slice(0, 4) === String(now.getFullYear())) return iso.slice(5, 10).replace("-", "/");
  return iso.slice(0, 10);
}

async function api(path, opts) {
  const r = await fetch(path, opts);
  let j;
  try {
    j = await r.json();
  } catch (e) {
    throw new Error(r.ok ? "服务返回了无法解析的内容" : `请求失败（${r.status}）`);
  }
  if (!r.ok) throw new Error(j.error || r.status);
  return j;
}
const postJSON = (url, body) =>
  api(url, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) });

/* ---------------------------------------------------------------- 反馈：提示条 / 按钮状态 / 悬停说明 */
function toast(msg, type = "ok") {
  const t = $("#toast");
  const ic = { ok: "check", err: "alert", info: "info" }[type] || "info";
  t.className = type;
  t.innerHTML = icon(ic) + `<span>${esc(msg)}</span>`;
  void t.offsetWidth; // 重新触发动画
  t.classList.add("show");
  clearTimeout(t._h);
  t._h = setTimeout(() => t.classList.remove("show"), type === "err" ? 4200 : 2400);
}
/* 包装异步回调：出错统一用红色提示条说明 */
const safe =
  (fn) =>
  async (...args) => {
    try {
      return await fn(...args);
    } catch (e) {
      toast(e.message || String(e), "err");
    }
  };
/* 进行中：按钮禁用 + 转圈（重新扫描按钮让自身图标旋转），结束后恢复 */
async function withBusy(btn, text, fn) {
  if (!btn) return fn();
  if (btn.disabled) return;
  const orig = btn.innerHTML;
  btn.disabled = true;
  btn.classList.add("busy");
  btn.setAttribute("aria-busy", "true");
  const lbl = btn.querySelector(".lbl");
  if (btn.id === "rescan") {
    if (lbl && text) lbl.textContent = text;
  } else {
    btn.innerHTML = '<span class="spin"></span>' + (text && !btn.classList.contains("icon") ? `<span class="lbl">${esc(text)}</span>` : "");
  }
  try {
    return await fn();
  } finally {
    btn.innerHTML = orig;
    btn.disabled = false;
    btn.classList.remove("busy");
    btn.removeAttribute("aria-busy");
  }
}
/* 完成：按钮短暂变成 ✓ + 文字，再恢复 */
function flash(btn, text) {
  if (!btn || !btn.isConnected) return;
  clearTimeout(btn._flashT);
  if (btn._orig == null) btn._orig = btn.innerHTML;
  btn.classList.add("done");
  const hasLabel = btn.querySelector(".lbl") || (!btn.classList.contains("icon") && btn.textContent.trim());
  btn.innerHTML = icon("check") + (hasLabel ? `<span class="lbl">${esc(text)}</span>` : "");
  btn._flashT = setTimeout(() => {
    btn.innerHTML = btn._orig;
    btn._orig = null;
    btn.classList.remove("done");
  }, 1500);
}

async function copyText(text, okMsg = "已复制", btn = null) {
  try {
    await navigator.clipboard.writeText(text);
  } catch (e) {
    // 部分内嵌浏览器不开放剪贴板 API，退回到选区复制
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.cssText = "position:fixed;opacity:0;top:0;left:0";
    document.body.append(ta);
    ta.select();
    const ok = document.execCommand("copy");
    ta.remove();
    if (!ok) {
      toast("复制失败：浏览器不允许访问剪贴板", "err");
      return false;
    }
  }
  flash(btn, "已复制");
  toast(okMsg);
  return true;
}

/* 保存文本文件：桌面版（pywebview）调原生「另存为」，浏览器里用 Blob 下载 */
async function saveText(filename, text, okMsg) {
  const bridge = window.pywebview && window.pywebview.api;
  if (bridge && bridge.save_text) {
    try {
      const res = await bridge.save_text(filename, text);
      if (res && res.ok) toast("已保存到 " + res.path);
      else if (res && res.cancelled) toast("已取消保存", "info");
      else toast("保存失败：" + ((res && res.error) || "未知错误"), "err");
    } catch (e) {
      toast("保存失败：" + e.message, "err");
    }
    return;
  }
  const a = document.createElement("a");
  a.href = URL.createObjectURL(new Blob([text], { type: "text/markdown" }));
  a.download = filename;
  a.click();
  URL.revokeObjectURL(a.href);
  toast(okMsg || "已下载");
}

/* 悬停说明：替代原生 title（原生的出现慢、字小），按钮的 aria-label 仍保留给读屏 */
const tipBox = $("#tip");
let tipTimer, tipEl;
function hideTip() {
  clearTimeout(tipTimer);
  tipEl = null;
  tipBox.classList.remove("show");
}
function showTip(el) {
  if (!el.isConnected || !el.dataset.tip) return;
  tipBox.textContent = el.dataset.tip;
  const r = el.getBoundingClientRect();
  tipBox.style.left = "0px";
  tipBox.style.top = "0px";
  tipBox.classList.add("show");
  const w = tipBox.offsetWidth,
    h = tipBox.offsetHeight;
  let top = r.bottom + 8;
  if (top + h > innerHeight - 8) top = r.top - h - 8;
  const left = Math.min(Math.max(8, r.left + r.width / 2 - w / 2), innerWidth - w - 8);
  tipBox.style.left = left + "px";
  tipBox.style.top = top + "px";
}
document.addEventListener("mouseover", (e) => {
  const el = e.target.closest?.("[data-tip]");
  if (el === tipEl) return;
  hideTip();
  if (!el) return;
  tipEl = el;
  tipTimer = setTimeout(() => showTip(el), 450);
});
document.addEventListener("mousedown", hideTip, true);
document.addEventListener("scroll", hideTip, true);
document.addEventListener("keydown", hideTip, true);

/* ---------------------------------------------------------------- 主题：跟随系统 → 浅色 → 深色 */
const THEMES = {
  auto: { icon: "monitor", label: "跟随系统", next: "light" },
  light: { icon: "sun", label: "浅色", next: "dark" },
  dark: { icon: "moon", label: "深色", next: "auto" },
};
function currentTheme() {
  return document.documentElement.dataset.theme || "auto";
}
function renderThemeBtn() {
  const t = THEMES[currentTheme()];
  const b = $("#themeBtn");
  b.innerHTML = icon(t.icon);
  b.dataset.tip = `主题：${t.label}（点击切换为${THEMES[t.next].label}）`;
  b.setAttribute("aria-label", b.dataset.tip);
}
$("#themeBtn").onclick = () => {
  const next = THEMES[currentTheme()].next;
  if (next === "auto") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = next;
  try {
    if (next === "auto") localStorage.removeItem("agenthub.theme");
    else localStorage.setItem("agenthub.theme", next);
  } catch (e) {}
  renderThemeBtn();
  if (tipEl === $("#themeBtn")) showTip(tipEl);
  toast("主题：" + THEMES[next].label, "info");
};
renderThemeBtn();

/* ---------------------------------------------------------------- 通用 */
function action(el, fn) {
  el.tabIndex = 0;
  el.setAttribute("role", "button");
  el.onclick = safe(fn);
  el.onkeydown = (e) => {
    if (e.target === el && (e.key === "Enter" || e.key === " ")) {
      e.preventDefault();
      el.click();
    }
  };
}
function active(selector, attr, value) {
  document.querySelectorAll(selector).forEach((el) => {
    const on = el.dataset[attr] === value;
    el.classList.toggle("on", on);
    el.setAttribute("aria-pressed", String(on));
  });
}
/* 空状态 / 出错状态：图标 + 标题 + 说明 + 可选按钮 */
function emptyState({ ic = "info", title, text = "", btn = null, error = false }) {
  const el = document.createElement("div");
  el.className = "empty" + (error ? " error" : "");
  el.innerHTML = `<div class="eic">${icon(ic)}</div><b>${esc(title)}</b>${text ? `<span>${esc(text)}</span>` : ""}`;
  if (btn) {
    const b = document.createElement("button");
    b.className = "btn secondary sm";
    b.innerHTML = icon(btn.icon || "refresh") + `<span class="lbl">${esc(btn.label)}</span>`;
    b.onclick = safe(() => withBusy(b, "", btn.fn));
    el.append(b);
  }
  return el;
}
function showDialog(d) {
  d._focus = document.activeElement;
  d.classList.add("show");
  d.setAttribute("role", "dialog");
  d.setAttribute("aria-modal", "true");
  d.setAttribute("aria-label", d.querySelector(".t")?.textContent || "对话框");
  (d.querySelector(".pb button, .pb input") || d.querySelector("button"))?.focus();
}
function closeDlg(d) {
  d.classList.remove("show");
  d._focus?.focus?.();
}
document.querySelectorAll("[data-close]").forEach((b) => (b.onclick = () => closeDlg(b.closest(".dlg"))));
document.querySelectorAll(".dlg").forEach((d) =>
  d.addEventListener("click", (e) => {
    if (e.target === d) closeDlg(d);
  }),
);

/* ---------------------------------------------------------------- 顶栏统计 + 工具筛选 */
async function loadStats() {
  const s = await api("/api/stats");
  state.total = s.total;
  const ts = $("#topstats");
  ts.innerHTML = `<span><b>${s.total}</b> 个会话 · <b>${fmtN(s.total_messages)}</b> 条消息</span>`;
  if (s.last_scan) {
    const d = new Date(s.last_scan);
    ts.dataset.tip = `上次扫描 ${d.toLocaleTimeString("zh-CN", { hour12: false })} · 每 ${s.auto_rescan_minutes} 分钟自动扫描`;
  }
  if (s.problems?.length) {
    // 扫描有问题时索引可能不是最新的：明确提示，点开看原因
    const b = document.createElement("button");
    b.className = "probs";
    b.innerHTML = icon("alert") + `${s.problems.length} 个扫描问题`;
    b.onclick = () => {
      $("#probList").innerHTML = s.problems.map((p) => `<div class="chosen">${esc(p)}</div>`).join("");
      showDialog($("#probDlg"));
    };
    ts.append(b);
  }
  const box = $("#chips");
  box.innerHTML = "";
  const filterTool = safe(async (tool) => {
    state.tool = tool;
    state.view = "sessions";
    active(".vt", "view", state.view);
    await Promise.all([loadStats(), loadList()]);
  });
  // 没有会话的工具不占位置（当前选中的除外）
  const tools = Object.keys(TOOLNAMES).filter((t) => s.by_tool[t]?.n || state.tool === t);
  for (const tool of ["", ...tools]) {
    const b = document.createElement("button");
    b.className = "fchip" + (state.tool === tool ? " on" : "");
    b.innerHTML =
      (tool ? `<span class="dot" style="background:${TOOLCOLOR[tool]}"></span>` : "") +
      esc(tool ? toolName(tool) : "全部") +
      `<b>${tool ? s.by_tool[tool]?.n || 0 : s.total}</b>`;
    b.setAttribute("aria-pressed", String(state.tool === tool));
    b.onclick = () => filterTool(tool);
    box.append(b);
  }
  renderWelcome(s, tools, filterTool);
}

/* 开始页：各工具会话数（点击即筛选）+ 最近的会话 */
async function renderWelcome(s, tools, filterTool) {
  if ($("#empty").style.display === "none") return;
  const cards = $("#toolCards");
  cards.innerHTML = "";
  for (const t of tools) {
    const c = document.createElement("button");
    c.className = "toolcard";
    c.style.setProperty("--tc", TOOLCOLOR[t]);
    c.dataset.tip = `只看 ${toolName(t)} 的会话`;
    c.innerHTML = `<span>${esc(toolName(t))}</span><b>${s.by_tool[t].n}</b><small>${fmtN(s.by_tool[t].msg)} 条消息</small>`;
    c.onclick = () => filterTool(t);
    cards.append(c);
  }
  const d = await api("/api/sessions?" + new URLSearchParams({ limit: 6, group: "all" }));
  const box = $("#recent");
  box.innerHTML = "";
  if (!d.sessions.length) {
    box.append(
      emptyState({
        ic: "chat",
        title: "还没有找到会话",
        text: "使用 Claude Code、Codex 等工具后点「重新扫描」",
      }),
    );
  }
  for (const r of d.sessions) {
    const row = document.createElement("button");
    row.className = "recentRow";
    row.innerHTML =
      `<em style="color:${TOOLCOLOR[r.tool]}">${esc(toolName(r.tool))}</em>` +
      `<span class="t">${esc(r.title)}</span><small>${esc(fmtWhen(r.iso))}</small>${icon("arrow-right")}`;
    row.onclick = safe(() => openSession(r));
    box.append(row);
  }
}

/* ---------------------------------------------------------------- 会话列表 */
function rowNode(s) {
  const wrap = document.createElement("div"),
    el = document.createElement("div"),
    key = keyOf(s);
  el.className = "row";
  el.dataset.key = key;
  el.classList.toggle("on", !!state.current && key === keyOf(state.current));
  el.classList.toggle("pick", state.sessSel.has(key));
  el.innerHTML =
    `<input type="checkbox" class="selbox rsel" aria-label="选择会话 ${esc(s.title)}" data-tip="勾选后可合并导出（可跨工具）">` +
    `<div class="ttl" title="${esc(s.title)}">${esc(s.title)}</div>` +
    `<div class="l2"><span class="tool" style="color:${TOOLCOLOR[s.tool]}">${esc(toolName(s.tool))}</span>` +
    `<span class="dir" title="${esc(s.cwd)}">${icon("folder")}<span>${esc(dirName(s.cwd))}</span></span>` +
    `<span class="dt" title="${esc(s.iso || "")}">${esc(fmtWhen(s.iso))}</span>` +
    `<span class="n">${s.n_messages} 条</span></div>`;
  action(el, () => openSession(s, el));
  const cb = el.querySelector("input");
  cb.checked = state.sessSel.has(key);
  cb.onclick = (e) => e.stopPropagation();
  cb.onkeydown = (e) => e.stopPropagation();
  cb.onchange = () => {
    if (cb.checked) state.sessSel.set(key, s);
    else state.sessSel.delete(key);
    el.classList.toggle("pick", cb.checked);
    updateLSel();
  };
  wrap.append(el);
  if (s.extra?.origin === "subagent" || s.extra?.parent_session_id) {
    const label = document.createElement("div");
    label.className = "treeMeta";
    label.innerHTML = icon("branch") + (s.extra.origin === "subagent" ? "子任务" : "派生会话");
    el.append(label);
  }
  if (s.children?.length) {
    const toggle = document.createElement("button"),
      branch = document.createElement("div");
    toggle.className = "treeToggle";
    branch.className = "branch";
    branch.hidden = !(state.expanded.has(key) || state.q);
    const update = () => {
      toggle.innerHTML = icon("chevron-right") + `${s.children.length} 个子任务`;
      toggle.setAttribute("aria-expanded", String(!branch.hidden));
    };
    update();
    toggle.onclick = (e) => {
      e.stopPropagation();
      branch.hidden = !branch.hidden;
      if (branch.hidden) state.expanded.delete(key);
      else state.expanded.add(key);
      update();
    };
    el.append(toggle);
    s.children.forEach((c) => branch.append(rowNode(c)));
    wrap.append(branch);
  }
  return wrap;
}
const filtersActive = () => !!(state.q || state.tool || state.cwd !== null);
async function clearFilters() {
  state.q = "";
  state.tool = "";
  state.cwd = null;
  $("#search").value = "";
  renderDirFilter();
  await Promise.all([loadStats(), loadList()]);
}
async function loadList(reset = true) {
  if (reset) state.offset = 0;
  const offset = state.offset,
    seq = ++state.listSeq;
  const p = new URLSearchParams({ tool: state.tool, q: state.q, offset, limit: 100, group: state.group });
  if (state.cwd !== null) p.set("cwd", state.cwd);
  const box = $("#list");
  let d;
  try {
    d = await api("/api/sessions?" + p);
  } catch (e) {
    if (seq === state.listSeq && reset) {
      box.innerHTML = "";
      box.append(
        emptyState({
          ic: "alert",
          error: true,
          title: "会话列表加载失败",
          text: e.message,
          btn: { label: "重试", fn: () => loadList(true) },
        }),
      );
    }
    throw e;
  }
  if (seq !== state.listSeq || state.view !== "sessions") return;
  if (reset) box.innerHTML = "";
  box.querySelectorAll(".loadm").forEach((x) => x.remove());
  if (!d.sessions.length && !offset) {
    box.append(
      filtersActive()
        ? emptyState({
            ic: "search",
            title: "没有匹配的会话",
            text: "换个关键词，或清除筛选条件",
            btn: { label: "清除筛选", icon: "x", fn: clearFilters },
          })
        : emptyState({
            ic: "chat",
            title: "还没有会话",
            text: "没有在本机找到任何工具的对话记录。使用 Claude Code、Codex 等工具后点「重新扫描」。",
          }),
    );
  }
  d.sessions.forEach((s) => box.append(rowNode(s)));
  const shown = offset + d.sessions.length;
  $("#lhL").textContent = shown < d.total ? `显示 ${shown} / ${d.total} 个` : `共 ${d.total} 个`;
  if (shown < d.total) {
    const b = document.createElement("button");
    b.className = "btn secondary sm loadm";
    b.innerHTML = icon("chevrons-down") + `<span class="lbl">加载更多（还有 ${d.total - shown} 个）</span>`;
    b.onclick = safe(() =>
      withBusy(b, "加载中…", async () => {
        state.offset = shown;
        try {
          await loadList(false);
        } catch (e) {
          state.offset = offset;
          throw e;
        }
      }),
    );
    box.append(b);
  }
}
async function loadCwd() {
  const seq = ++state.listSeq,
    d = await api("/api/cwd");
  if (seq !== state.listSeq || state.view !== "cwd") return;
  const box = $("#list");
  box.innerHTML = "";
  $("#lhL").textContent = `${d.groups.length} 个工作目录`;
  if (!d.groups.length) box.append(emptyState({ ic: "folder", title: "还没有工作目录" }));
  for (const g of d.groups) {
    const el = document.createElement("div");
    el.className = "cwdrow";
    el.innerHTML =
      `<div class="l1">${icon("folder")}<span class="p">${esc(dirName(g.cwd))}</span>` +
      `<span class="n" title="会话数">${g.n_sessions}</span></div>` +
      `<div class="full" title="${esc(g.cwd)}">${esc(g.cwd || "未知目录")}</div>` +
      `<div class="l2">${g.tools.map((t) => `<span style="color:${TOOLCOLOR[t]}">${esc(toolName(t))}</span>`).join("")}</div>`;
    action(el, async () => {
      state.cwd = g.cwd;
      state.tool = "";
      state.view = "sessions";
      renderDirFilter();
      active(".vt", "view", state.view);
      await Promise.all([loadStats(), loadList()]);
    });
    box.append(el);
  }
}
function renderDirFilter() {
  const df = $("#dirFilter");
  df.style.display = state.cwd === null ? "none" : "flex";
  df.querySelector(".p").textContent = state.cwd || "未知目录";
  df.querySelector(".p").title = state.cwd || "";
}
$("#dirFilter button").onclick = safe(async () => {
  state.cwd = null;
  renderDirFilter();
  await loadList();
});
/* 列表里用 ↑ / ↓ 移动焦点，Enter 打开 */
$("#list").addEventListener("keydown", (e) => {
  if (!["ArrowDown", "ArrowUp"].includes(e.key) || !e.target.matches(".row, .cwdrow")) return;
  const rows = [...$("#list").querySelectorAll(".row, .cwdrow")].filter((r) => r.getClientRects().length);
  const next = rows[rows.indexOf(e.target) + (e.key === "ArrowDown" ? 1 : -1)];
  if (next) {
    e.preventDefault();
    next.focus();
    next.scrollIntoView({ block: "nearest" });
  }
});

/* ---------------------------------------------------------------- 左侧会话多选（可跨工具） */
function updateLSel() {
  const n = state.sessSel.size,
    by = {};
  for (const s of state.sessSel.values()) by[s.tool] = (by[s.tool] || 0) + 1;
  $("#lselN").textContent = n;
  $("#lselTools").textContent = Object.entries(by)
    .map(([t, k]) => `${toolName(t)} ${k}`)
    .join(" · ");
  $("#lsel").classList.toggle("show", n > 0);
}
const sessItems = () => [...state.sessSel.values()].map((s) => ({ tool: s.tool, id: s.session_id }));
function clearSessSel() {
  state.sessSel.clear();
  document.querySelectorAll("#list .row.pick").forEach((r) => {
    r.classList.remove("pick");
    r.querySelector(".rsel").checked = false;
  });
  updateLSel();
}
$("#lselClear").onclick = clearSessSel;
$("#lselExport").onclick = safe(() =>
  withBusy($("#lselExport"), "生成中…", async () =>
    showExport(await postJSON("/api/export-multi", { items: sessItems() })),
  ),
);
$("#lselManage").onclick = () => {
  const list = $("#selectionList");
  list.innerHTML = "";
  for (const [key, s] of state.sessSel) {
    const row = document.createElement("div");
    row.className = "chosen";
    row.innerHTML =
      `<span><em style="color:${TOOLCOLOR[s.tool]}">${esc(toolName(s.tool))}</em>${esc(s.title)}</span>` +
      `<button class="btn ghost sm">${icon("x")}<span class="lbl">移除</span></button>`;
    row.querySelector("button").onclick = () => {
      state.sessSel.delete(key);
      row.remove();
      updateLSel();
      document.querySelectorAll(".row").forEach((el) => {
        if (el.dataset.key === key) {
          el.classList.remove("pick");
          el.querySelector("input").checked = false;
        }
      });
      if (!state.sessSel.size) closeDlg($("#selectionDlg"));
    };
    list.append(row);
  }
  showDialog($("#selectionDlg"));
};

/* ---------------------------------------------------------------- 会话详情 */
function updateCount() {
  const label = { chat: "对话", user: "用户输入", ai: "AI 回答", full: "全部记录" }[state.msgMode];
  $("#msgcount").textContent = `${label} ${state.msgTotal} 条`;
}
/* DSH 等工具的协作事件：按来源给出可读标签 */
const EVENT_LABELS = [
  ["agent-message", "子任务回报"],
  ["subagent-report", "子任务回报"],
  ["subagent-settled", "子任务结束"],
  ["coordinator", "主任务来信"],
  [":goal", "目标轮次"],
  ["subagent/catalog", "创建子任务"],
  ["goal/change", "目标"],
  ["tool-workflow", "工作流"],
  ["subagent-activity", "子代理"],
  ["context-compaction", "上下文压缩"],
  ["claude:bash", "终端命令"],
];
const eventLabel = (m) => (EVENT_LABELS.find(([k]) => (m.source || "").includes(k)) || [0, "协作"])[1];
async function openById(tool, id) {
  const d = await api("/api/session/" + encodeURIComponent(tool) + "/" + encodeURIComponent(id));
  await openSession(d.session);
}
const CHEV = icon("chevron-right", "chev");
function renderEvent(m) {
  const el = document.createElement("div");
  el.className = "proc event";
  const short = m.text.length <= 160 && !m.text.includes("\n");
  const first = (m.text.split("\n").find((l) => l.trim()) || "").slice(0, 120);
  const target = (m.source || "").includes("coordinator") ? "打开主任务" : "打开子任务";
  const ic = (m.source || "").includes("claude:bash") ? "terminal" : "branch";
  el.innerHTML =
    '<input type="checkbox" class="selbox"><div class="pt"><div class="evh"><b>' +
    icon(ic) +
    esc(eventLabel(m)) +
    "</b><span>" +
    esc(short ? m.text : first) +
    "</span>" +
    (m.link ? `<button class="mbtn" data-open>${esc(target)}${icon("arrow-right")}</button>` : "") +
    "</div>" +
    (short
      ? ""
      : `<details><summary>${CHEV}<span>展开全文</span><small>${m.text.length} 字</small></summary><div class="md">${renderMarkdown(m.text)}</div></details>`) +
    "</div>";
  if (m.link) el.querySelector("[data-open]").onclick = safe(() => openById(state.current.tool, m.link));
  return withSel(el, m);
}
function renderMsg(m) {
  if (m.kind === "event") return renderEvent(m);
  if (m.kind === "tool_call" || m.kind === "tool_result") {
    const call = m.kind === "tool_call";
    const raw = (call ? m.tool_args : m.tool_output) || "";
    const preview = raw.replace(/\s+/g, " ").slice(0, 140);
    const el = document.createElement("div");
    el.className = "proc " + (call ? "call" : "result");
    el.innerHTML =
      `<input type="checkbox" class="selbox"><details><summary>${CHEV}${icon(call ? "terminal" : "reply")}` +
      `<span>${call ? "调用" : "结果"}</span><b>${esc(m.tool_name || m.call_id || "工具")}</b>` +
      `<small class="pv">${esc(preview)}</small><small>${raw.length} 字</small></summary>` +
      `<button class="mbtn" data-copy-process>${icon("copy")}<span class="lbl">复制全文</span></button><pre>${esc(raw)}</pre></details>`;
    const b = el.querySelector("[data-copy-process]");
    b.onclick = () => copyText(raw, "已复制全文", b);
    return withSel(el, m);
  }
  if (m.kind === "thinking") {
    const el = document.createElement("div");
    el.className = "think";
    el.innerHTML =
      `<input type="checkbox" class="selbox"><details><summary>${CHEV}${icon("bulb")}<span>思考</span>` +
      `<small>${m.text.length} 字${m.ts ? " · " + esc(m.ts.slice(11)) : ""}</small></summary>` +
      `<div class="tb">${esc(m.text)}</div></details>`;
    return withSel(el, m);
  }
  const el = document.createElement("div");
  const user = m.role === "user";
  el.className = "msg " + (user ? "user" : "asst" + (m.final ? "" : " interim"));
  el._raw = m.text;
  el.innerHTML = `
    <div class="hd"><input type="checkbox" class="selbox" data-tip="选择（按住 Shift 连选）">
      <span class="who">${icon(user ? "user" : "bot")}${user ? "用户" : m.final ? "助手" : "助手 · 过程"}</span>
      <span class="ts">${esc(m.ts)}</span>
      <span class="acts">
        <button class="mbtn" data-act="raw" data-tip="切换 Markdown 渲染 / 原始文本">${icon("code")}<span class="lbl">源码</span></button>
        <button class="mbtn" data-act="copy" data-tip="复制这条消息的原文">${icon("copy")}<span class="lbl">复制</span></button>
      </span></div>
    <div class="bd md">${renderMarkdown(m.text)}</div>
    <button class="btn secondary sm foldbtn" data-act="fold"></button>`;
  return withSel(el, m);
}
function withSel(el, m) {
  el.querySelector(".selbox").setAttribute("aria-label", "选择第 " + (m.i + 1) + " 条记录");
  el._m = m;
  el.dataset.i = m.i;
  el.dataset.mid = m.id;
  if (state.sel.has(m.id)) {
    el.classList.add("sel");
    el.querySelector(".selbox").checked = true;
  }
  return el;
}
const foldLabel = (folded) =>
  folded ? icon("chevrons-down") + '<span class="lbl">展开全文</span>' : icon("chevron-up") + '<span class="lbl">收起</span>';
/* 高度超过阈值的消息默认折叠（需在插入 DOM 后测量） */
function applyFold(el) {
  const tall = el.querySelector(".bd").scrollHeight > 680;
  el.classList.toggle("foldable", tall);
  el.classList.toggle("folded", tall);
  el.querySelector(".foldbtn").innerHTML = foldLabel(true);
}
/* 宽度变化后重新判断折叠；用户手动展开的保持展开 */
let foldTimer;
new ResizeObserver(() => {
  clearTimeout(foldTimer);
  foldTimer = setTimeout(
    () =>
      $("#msgs")
        .querySelectorAll(".msg")
        .forEach((el) => {
          if (!el._expanded) applyFold(el);
        }),
    150,
  );
}).observe($("#msgs"));

$("#meta").addEventListener(
  "click",
  safe(async (e) => {
    const t = e.target.closest("[data-meta]");
    if (!t || !state.current) return;
    if (t.dataset.meta === "id") {
      await copyText(state.current.session_id, "已复制会话 ID");
      return;
    }
    state.cwd = state.current.cwd;
    state.tool = "";
    state.q = "";
    $("#search").value = "";
    renderDirFilter();
    state.view = "sessions";
    active(".vt", "view", state.view);
    document.body.classList.remove("sidebar-off");
    await Promise.all([loadStats(), loadList()]);
    toast("左侧列表已只显示这个目录的会话", "info");
  }),
);

function remember() {
  if (state.current)
    state.positions.set(keyOf(state.current), {
      offset: state.msgOffset,
      top: $("#msgs").scrollTop,
      mode: state.msgMode,
      order: state.msgOrder,
    });
}
async function openSession(s, el, anchor = "") {
  remember();
  clearTimeout(findTimer);
  const changed = !state.current || keyOf(state.current) !== keyOf(s);
  const pos = state.positions.get(keyOf(s));
  state.query = "";
  $("#findText").value = "";
  $("#msgcard").classList.remove("finding");
  $("#findToggle").classList.remove("on");
  state.matches = [];
  state.matchIndex = 0;
  document.body.classList.add("reading");
  if (pos) {
    state.msgMode = pos.mode;
    state.msgOrder = pos.order;
  }
  if (anchor) state.msgMode = "full";
  active("[data-mode]", "mode", state.msgMode);
  active("[data-order]", "order", state.msgOrder);

  state.current = s;
  state.msgOffset = 0;
  document.querySelectorAll(".row").forEach((x) => x.classList.toggle("on", x.dataset.key === keyOf(s)));
  // 刷新 / 分享链接可直接回到该会话
  history.replaceState(null, "", "#" + sessPath(s) + (anchor ? "?message=" + encodeURIComponent(anchor) : ""));
  $("#empty").style.display = "none";
  $("#headcard").style.display = "block";
  $("#msgcard").style.display = "flex";
  $("#jump").style.display = "flex";
  $("#hTitle").innerHTML =
    `<span class="tooltag" style="color:${TOOLCOLOR[s.tool]}">${esc(toolName(s.tool))}</span>${esc(s.title)}`;
  $("#hTitle").title = s.title;
  if (changed) clearSel();
  // 元信息压成一行；没有值的项不显示
  const same = (s.iso2 || "").slice(0, 10) === (s.iso || "").slice(0, 10);
  const span =
    s.iso2 && s.iso && s.iso2 !== s.iso ? `${s.iso2} → ${same ? s.iso.slice(11) : s.iso.slice(5)}` : s.iso || s.iso2;
  const counts = [s.n_messages && `${s.n_messages} 条消息`, s.n_tool_calls && `${s.n_tool_calls} 次工具调用`]
    .filter(Boolean)
    .join(" · ");
  const model = s.extra && s.extra.model;
  $("#meta").innerHTML = [
    s.cwd &&
      `<span class="mi" style="flex:0 1 auto">${icon("folder")}<span class="mono link" data-meta="cwd" data-tip="点击：左侧只显示这个目录的会话">${esc(s.cwd)}</span></span>`,
    span && `<span class="mi">${esc(span)}</span>`,
    counts && `<span class="mi">${counts}</span>`,
    model && `<span class="mi mono">${esc(model)}</span>`,
    `<span class="mi"><span class="mono link" data-meta="id" data-tip="点击复制完整会话 ID">ID ${esc(s.session_id.replace(/^session-/, "").slice(0, 8))}</span></span>`,
    s.extra?.trace_rebuild &&
      `<span class="badge" data-tip="WorkBuddy 的消息正文在云端，这里由本地 traces 重建">trace 重建</span>`,
  ]
    .filter(Boolean)
    .join("");

  if (pos && !anchor) state.msgOffset = pos.offset;
  await loadMessages(true, anchor);
  if (state.current !== s) return;
  if (pos && !anchor) $("#msgs").scrollTop = pos.top;
  if (s.extra?.parent_session_id) {
    const b = document.createElement("button");
    b.className = "mbtn";
    b.innerHTML = icon("arrow-up") + (s.extra.origin === "subagent" ? "父任务" : "派生自");
    b.onclick = safe(() => openById(s.tool, s.extra.parent_session_id));
    $("#meta").append(b);
  }
  if (state.children.length) {
    const b = document.createElement("button");
    b.className = "mbtn";
    b.innerHTML = icon("branch") + `子任务 ${state.children.length}` + icon("chevron-down");
    b.onclick = showChildren;
    $("#meta").append(b);
  }
}
function busy(on, text) {
  $("#loading").classList.toggle("show", !!on);
  $("#msgs").classList.toggle("dim", !!on);
  if (text) $("#loadingText").textContent = text;
}
async function loadMessages(reset = true, anchor = "") {
  const s = state.current;
  if (!s) return;
  const seq = ++state.msgSeq;
  busy(true, state.query ? "搜索中…" : "读取对话…");
  const p = new URLSearchParams({
    offset: state.msgOffset,
    order: state.msgOrder,
    view: state.msgMode,
    q: state.query,
    anchor,
  });
  try {
    const d = await api("/api/session/" + sessPath(s) + "?" + p);
    if (seq !== state.msgSeq) return;
    state.msgTotal = d.total;
    state.msgOffset = d.offset;
    state.children = d.session.children || [];
    state.matches = d.matches || [];
    const box = $("#msgs");
    if (reset) box.innerHTML = "";
    box.querySelectorAll(".loadm").forEach((x) => x.remove());
    if (!d.messages.length && reset) {
      const hint = {
        user: "这个会话没有用户输入",
        ai: "这个会话还没有 AI 的最终回答",
        chat: "这个会话没有可显示的对话，试试「全程」视图",
      }[state.msgMode];
      box.append(emptyState({ ic: "chat", title: "没有内容", text: hint || "" }));
    }
    for (const m of d.messages) {
      const el = renderMsg(m);
      box.append(el);
      if (el.classList.contains("msg")) applyFold(el);
    }
    updateCount();
    const fc = $("#findCount");
    fc.textContent = state.query ? (state.matches.length ? `${state.matches.length} 处匹配` : "无匹配") : "";
    fc.classList.toggle("none", !!state.query && !state.matches.length);
    const next = d.offset + d.messages.length;
    if (next < d.total) {
      const b = document.createElement("button");
      b.className = "btn secondary sm loadm";
      b.innerHTML = icon("chevrons-down") + `<span class="lbl">加载后续（${next} / ${d.total}）</span>`;
      b.onclick = safe(() =>
        withBusy(b, "加载中…", async () => {
          const old = state.msgOffset;
          state.msgOffset = next;
          try {
            await loadMessages(false);
          } catch (e) {
            state.msgOffset = old;
            throw e;
          }
        }),
      );
      box.append(b);
    }
    if (reset) box.scrollTop = 0;
    const target = anchor || (reset ? state.matches[0] : "");
    if (target) {
      const el = [...box.querySelectorAll("[data-mid]")].find((x) => x.dataset.mid === target);
      if (el) {
        el.querySelectorAll("details").forEach((x) => (x.open = true));
        el.classList.remove("focus-msg");
        void el.offsetWidth;
        el.classList.add("focus-msg");
        el.scrollIntoView({ block: "center" });
      }
    }
  } catch (e) {
    if (seq === state.msgSeq) {
      if (reset) {
        const box = $("#msgs");
        box.innerHTML = "";
        box.append(
          emptyState({
            ic: "alert",
            error: true,
            title: "读取会话失败",
            text: e.message,
            btn: { label: "重试", fn: () => loadMessages(true, anchor) },
          }),
        );
      }
      throw e;
    }
  } finally {
    if (seq === state.msgSeq) busy(false);
  }
}
function showChildren() {
  const list = $("#childList");
  list.innerHTML = "";
  for (const c of state.children) {
    const row = document.createElement("button");
    row.className = "chosen childRow";
    row.innerHTML =
      "<span>" +
      esc(c.title) +
      "</span><small>" +
      esc([c.origin === "subagent" ? "子代理" : "派生", c.iso, c.n_messages + " 条"].join(" · ")) +
      "</small>";
    row.onclick = safe(async () => {
      closeDlg($("#childDlg"));
      await openById(c.tool, c.session_id);
    });
    list.append(row);
  }
  showDialog($("#childDlg"));
}

/* ---------------------------------------------------------------- 消息多选：按稳定消息 ID 记录，Shift 连选 */
function clearSel() {
  state.sel.clear();
  state.lastSel = null;
  document.querySelectorAll("#msgs .sel").forEach((el) => {
    el.classList.remove("sel");
    el.querySelector(".selbox").checked = false;
  });
  updateSelBar();
}
function setSel(el, on) {
  const i = el._m.id;
  if (on) state.sel.set(i, el._m);
  else state.sel.delete(i);
  el.classList.toggle("sel", on);
  el.querySelector(".selbox").checked = on;
}
function updateSelBar() {
  $("#selN").textContent = state.sel.size;
  $("#msgcard").classList.toggle("has-sel", state.sel.size > 0);
}
function onSelClick(box, shift) {
  const el = box.closest("[data-i]");
  const items = [...$("#msgs").querySelectorAll("[data-i]")];
  const cur = items.indexOf(el),
    last = items.indexOf(state.lastSel);
  if (shift && last >= 0) {
    // 连选：把上次点击到本次之间的条目都设成本次的状态
    const [a, b] = cur < last ? [cur, last] : [last, cur];
    items.slice(a, b + 1).forEach((x) => setSel(x, box.checked));
  } else setSel(el, box.checked);
  state.lastSel = el;
  updateSelBar();
}
/* 选中内容的纯文本（Markdown）：与交接文档中的消息格式一致 */
function selText() {
  return [...state.sel.values()]
    .sort((a, b) => a.i - b.i)
    .map((m) => {
      if (m.kind === "tool_call") return `> 工具调用 \`${m.tool_name}\` ${m.tool_args}`;
      if (m.kind === "tool_result") return `> 工具结果 ${m.tool_name ? m.tool_name + " → " : ""}${m.tool_output}`;
      if (m.kind === "thinking") return `<details><summary>思考</summary>\n\n${m.text.trim()}\n\n</details>`;
      return `### ${m.role === "user" ? "用户" : "助手"}${m.ts ? " · " + m.ts : ""}\n\n${m.text.trim()}`;
    })
    .join("\n\n");
}
$("#selAll").onclick = () => {
  $("#msgs")
    .querySelectorAll("[data-i]")
    .forEach((el) => setSel(el, true));
  updateSelBar();
  toast(`已选中 ${state.sel.size} 条`, "info");
};
$("#selClear").onclick = clearSel;
$("#selCopy").onclick = () => copyText(selText(), `已复制 ${state.sel.size} 条`, $("#selCopy"));
$("#selExport").onclick = safe(() => {
  const s = state.current;
  if (!s || !state.sel.size) return;
  return withBusy($("#selExport"), "生成中…", async () =>
    showExport(await postJSON(`/api/excerpt/${sessPath(s)}`, { message_ids: [...state.sel.keys()] })),
  );
});

$("#msgs").addEventListener("change", (e) => {
  if (e.target.classList.contains("selbox")) onSelClick(e.target, e.target._shift);
});
$("#msgs").addEventListener("click", (e) => {
  if (e.target.classList.contains("selbox")) {
    e.target._shift = e.shiftKey;
    return;
  }
  const b = e.target.closest("[data-act]");
  if (!b) return;
  const el = b.closest(".msg");
  const act = b.dataset.act;
  if (act === "copy") copyText(el._raw, "已复制这条消息", b);
  else if (act === "copycode") copyText(b.closest(".codeblk").querySelector("pre").innerText, "已复制代码", b);
  else if (act === "raw") {
    const bd = el.querySelector(".bd"),
      raw = !bd.classList.contains("raw");
    bd.classList.toggle("raw", raw);
    bd.classList.toggle("md", !raw);
    if (raw) bd.textContent = el._raw;
    else bd.innerHTML = renderMarkdown(el._raw);
    b.classList.toggle("on", raw);
    b.querySelector(".lbl").textContent = raw ? "渲染" : "源码";
    applyFold(el);
  } else if (act === "fold") {
    const folded = el.classList.toggle("folded");
    el._expanded = !folded;
    b.innerHTML = foldLabel(folded);
    if (folded) el.scrollIntoView({ block: "nearest" });
  }
});
/* 代码块复制（导出预览里的代码块） */
document.addEventListener("click", (e) => {
  const b = e.target.closest('[data-act="copycode"]');
  if (b && !b.closest("#msgs")) copyText(b.closest(".codeblk").querySelector("pre").textContent, "已复制代码", b);
});
$("#jTop").onclick = () => $("#msgs").scrollTo({ top: 0, behavior: "smooth" });
$("#jBot").onclick = () => $("#msgs").scrollTo({ top: $("#msgs").scrollHeight, behavior: "smooth" });

/* ---------------------------------------------------------------- 导出 */
$("#btnExport").onclick = safe(() => {
  const s = state.current;
  if (!s) return;
  // 导出跟随当前视图：对话 → 仅最终输出；只看用户 / 只看 AI / 全程 → 同名模式
  const mode = state.msgMode === "chat" ? "final" : state.msgMode;
  return withBusy($("#btnExport"), "生成中…", async () =>
    showExport(await api(`/api/export/${sessPath(s)}?mode=${mode}`)),
  );
});
function showExport(d) {
  window._lastExport = d;
  $("#mdName").textContent = d.filename;
  $("#mdMode").textContent =
    { full: "完整过程", final: "仅最终输出", user: "只看用户", ai: "只看 AI", multi: `合并 ${d.count} 个会话` }[d.mode] ||
    `节选 ${d.count} 条`;
  $("#mdpre").textContent = d.markdown;
  if ($("#box").classList.contains("preview")) $("#mdview").innerHTML = renderMarkdown(d.markdown);
  showDialog($("#modal"));
  $("#copyMd").focus();
}
document.querySelectorAll("[data-md]").forEach((b) =>
  action(b, () => {
    const pv = b.dataset.md === "preview";
    active("[data-md]", "md", b.dataset.md);
    $("#box").classList.toggle("preview", pv);
    if (pv && window._lastExport) $("#mdview").innerHTML = renderMarkdown(window._lastExport.markdown);
  }),
);
$("#closeMd").onclick = () => closeDlg($("#modal"));
$("#modal").onclick = (e) => {
  if (e.target.id === "modal") closeDlg($("#modal"));
};
$("#copyMd").onclick = () => {
  const d = window._lastExport;
  if (d) copyText(d.markdown, "已复制全文，粘贴给任意 agent 即可交接", $("#copyMd"));
};
$("#dlMd").onclick = () => {
  const d = window._lastExport;
  if (!d) return;
  saveText(
    d.filename,
    d.markdown,
    d.mode === "excerpt" || d.mode === "multi" ? "已下载" : "已下载（~/.agenthub/exports/ 也存了一份）",
  );
};

/* ---------------------------------------------------------------- 搜索 / 重扫 */
let searchTimer;
$("#search").oninput = (e) => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(() => {
    state.q = e.target.value.trim();
    state.view = "sessions";
    active(".vt", "view", state.view);
    safe(loadList)(true);
  }, 250);
};
$("#rescan").onclick = safe(() =>
  withBusy($("#rescan"), "扫描中…", async () => {
    const before = state.total;
    let d;
    try {
      d = await api("/api/scan", { method: "POST" });
    } catch (e) {
      await loadStats().catch(() => {}); // 扫描问题会显示在顶栏
      throw new Error("扫描失败：" + e.message);
    }
    await loadStats();
    await (state.view === "cwd" ? loadCwd() : loadList(true));
    const diff = before == null ? 0 : d.total - before;
    toast(`扫描完成，共 ${d.total} 个会话` + (diff > 0 ? `（新增 ${diff}）` : diff < 0 ? `（减少 ${-diff}）` : "，没有变化"));
  }),
);

/* ---------------------------------------------------------------- 视图切换 */
$("#toggleSidebar").onclick = () => {
  if (innerWidth <= 720) document.body.classList.remove("reading");
  else document.body.classList.toggle("sidebar-off");
};
$("#backList").onclick = () => {
  remember();
  document.body.classList.remove("reading");
};
document.querySelectorAll(".vt").forEach((b) =>
  action(b, async () => {
    state.view = b.dataset.view;
    active(".vt", "view", state.view);
    await (state.view === "cwd" ? loadCwd() : loadList());
  }),
);
$("#groupMode").onchange = safe(async (e) => {
  state.group = e.target.value;
  state.view = "sessions";
  active(".vt", "view", state.view);
  await loadList();
});
for (const [attr, key] of [
  ["mode", "msgMode"],
  ["order", "msgOrder"],
])
  document.querySelectorAll("[data-" + attr + "]").forEach((b) =>
    action(b, async () => {
      if (state[key] === b.dataset[attr]) return;
      state[key] = b.dataset[attr];
      active("[data-" + attr + "]", attr, state[key]);
      state.msgOffset = 0;
      await loadMessages();
    }),
  );

/* ---------------------------------------------------------------- 会话内搜索 */
let findTimer;
$("#findText").oninput = (e) => {
  clearTimeout(findTimer);
  const text = e.target.value;
  findTimer = setTimeout(
    safe(async () => {
      state.query = text.trim();
      state.matchIndex = 0;
      state.msgOffset = 0;
      await loadMessages();
    }),
    250,
  );
};
$("#findText").onkeydown = (e) => {
  if (e.key !== "Enter") return;
  e.preventDefault();
  safe(moveMatch)(e.shiftKey ? -1 : 1);
};
async function moveMatch(delta) {
  if (!state.matches.length) return;
  state.matchIndex = (state.matchIndex + delta + state.matches.length) % state.matches.length;
  await loadMessages(true, state.matches[state.matchIndex]);
  $("#findCount").textContent = `${state.matchIndex + 1} / ${state.matches.length}`;
}
function openFind() {
  $("#msgcard").classList.add("finding");
  $("#findToggle").classList.add("on");
  $("#findText").focus();
  $("#findText").select();
}
/* 关闭时清空查询 */
function closeFind() {
  $("#msgcard").classList.remove("finding");
  $("#findToggle").classList.remove("on");
  if ($("#findText").value) {
    $("#findText").value = "";
    $("#findText").dispatchEvent(new Event("input"));
  }
}
$("#findToggle").onclick = () => ($("#msgcard").classList.contains("finding") ? closeFind() : openFind());
$("#findClose").onclick = closeFind;
$("#findPrev").onclick = safe(() => moveMatch(-1));
$("#findNext").onclick = safe(() => moveMatch(1));

/* ---------------------------------------------------------------- 快捷键 */
document.addEventListener("keydown", (e) => {
  const modal = document.querySelector('.show[aria-modal="true"]');
  if (e.key === "Escape") {
    if (modal) closeDlg(modal);
    else if ($("#msgcard").classList.contains("finding")) closeFind();
    else if (state.sel.size) clearSel();
    else if (state.sessSel.size) clearSessSel();
    return;
  }
  // 对话框内 Tab 循环
  if (e.key === "Tab" && modal) {
    const items = [...modal.querySelectorAll('button,input,textarea,select,[tabindex="0"]')].filter(
      (x) => !x.disabled && x.getClientRects().length,
    );
    if (!items.length) return;
    const first = items[0],
      last = items.at(-1);
    if (e.shiftKey && document.activeElement === first) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && document.activeElement === last) {
      e.preventDefault();
      first.focus();
    }
    return;
  }
  const typing = e.target.closest?.("input, textarea, select");
  // ⌘/Ctrl+F：会话内搜索；⌘/Ctrl+K 或「/」：搜索会话
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f" && state.current && !modal) {
    e.preventDefault();
    openFind();
  } else if (((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") || (e.key === "/" && !typing && !e.metaKey && !e.ctrlKey)) {
    e.preventDefault();
    document.body.classList.remove("sidebar-off", "reading");
    $("#search").focus();
    $("#search").select();
  }
});

/* ---------------------------------------------------------------- 启动 */
async function openHash(hash) {
  const [path, q = ""] = hash.replace(/^#/, "").split("?"),
    [tool, id] = path.split("/").map(decodeURIComponent);
  if (!tool || !id) return;
  const d = await api("/api/session/" + encodeURIComponent(tool) + "/" + encodeURIComponent(id) + "?view=chat");
  await openSession(d.session, null, new URLSearchParams(q).get("message") || "");
}
window.addEventListener(
  "hashchange",
  safe(() => openHash(location.hash)),
);
(async () => {
  try {
    await Promise.all([loadStats(), loadList()]);
  } catch (e) {
    const box = $("#list");
    box.innerHTML = "";
    box.append(
      emptyState({
        ic: "alert",
        error: true,
        title: "加载失败",
        text: e.message,
        btn: { label: "重新加载", fn: async () => location.reload() },
      }),
    );
    return;
  }
  await safe(openHash)(location.hash);
})();
